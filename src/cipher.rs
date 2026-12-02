//! `--encrypt`: AES-256-CTR over every chunk, the key derived with scrypt, the manifest sealed
//! with AES-256-GCM. Byte-compatible with the original build in both directions, so a backup
//! encrypted by either restores with the other.

use std::io::{Read, Seek, SeekFrom, Write};

use aes_gcm::Aes256Gcm;
use aes_gcm::aead::Nonce;
use aes_gcm::aead::{Aead, KeyInit, Payload};
use anyhow::{Result, bail};
use ctr::cipher::{KeyIvInit, StreamCipher, StreamCipherSeek};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

use crate::manifest::{Manifest, is_hex};

type Aes256Ctr = ctr::Ctr128BE<aes::Aes256>;

/// Pinned to manifest version 2 and never read from a manifest: a manifest naming its own N
/// would let a stranger decide how much memory this machine allocates.
const SCRYPT_LOG_N: u8 = 16;
const SCRYPT_R: u32 = 8;
const SCRYPT_P: u32 = 1;
const KEY_BYTES: usize = 32;
const SALT_BYTES: usize = 16;
const IV_BYTES: usize = 8;
const NONCE_BYTES: usize = 12;
const TAG_BYTES: usize = 16;

/// Large enough that a 1800MB chunk is a couple of hundred reads, and a multiple of the AES
/// block so a full pass never needs the partial-block path.
const IN_PLACE_BLOCK: usize = 8 * 1024 * 1024;

fn random_hex(len: usize) -> String {
    let mut bytes = vec![0u8; len];
    rand::fill(&mut bytes[..]);
    hex::encode(bytes)
}

pub fn new_salt() -> String {
    random_hex(SALT_BYTES)
}

/// Fresh for every attempt at a chunk, never derived from its index.
pub fn new_iv() -> String {
    random_hex(IV_BYTES)
}

/// scrypt with the pinned parameters, over the NFC form of the secret: both spellings of an
/// accented passphrase have to derive the same key.
pub fn scrypt_key(secret: &str, salt: &[u8]) -> [u8; KEY_BYTES] {
    let normalized: String = secret.nfc().collect();
    let params =
        scrypt::Params::new(SCRYPT_LOG_N, SCRYPT_R, SCRYPT_P).expect("pinned scrypt parameters");
    let mut out = [0u8; KEY_BYTES];
    scrypt::scrypt(normalized.as_bytes(), salt, &params, &mut out).expect("32-byte output");
    out
}

#[derive(Clone)]
pub struct Keys {
    pub chunk_key: [u8; KEY_BYTES],
    pub manifest_key: [u8; KEY_BYTES],
}

/// Two keys, because GCM is CTR inside: one key used for both would let a counter block of the
/// manifest seal coincide with a counter block of some chunk.
pub fn derive_keys(password: &str, salt: &str) -> Result<Keys> {
    let salt_bytes = hex::decode(salt)?;
    let master = scrypt_key(password, &salt_bytes);
    let hk = hkdf::Hkdf::<Sha256>::new(Some(&salt_bytes), &master);
    let mut chunk_key = [0u8; KEY_BYTES];
    let mut manifest_key = [0u8; KEY_BYTES];
    hk.expand(b"telstore v2 chunk key", &mut chunk_key)
        .expect("32-byte okm");
    hk.expand(b"telstore v2 manifest key", &mut manifest_key)
        .expect("32-byte okm");
    Ok(Keys {
        chunk_key,
        manifest_key,
    })
}

/// What an unfinished upload keeps on disk instead of the password: enough to refuse a resume
/// under a different one.
pub fn password_check(keys: &Keys) -> String {
    let mut mac =
        <Hmac<Sha256> as KeyInit>::new_from_slice(&keys.manifest_key).expect("any key length");
    mac.update(b"telstore v2 password check");
    hex::encode(mac.finalize().into_bytes())
}

/// CTR at any offset inside a chunk: the counter block for byte `offset` is the chunk's iv
/// followed by the 64-bit block number.
#[derive(Clone)]
pub struct ChunkCipher {
    key: [u8; KEY_BYTES],
    prefix: [u8; IV_BYTES],
}

impl ChunkCipher {
    pub fn new(chunk_key: &[u8; KEY_BYTES], iv: &str) -> Result<Self> {
        let bytes = hex::decode(iv)?;
        if bytes.len() != IV_BYTES {
            bail!("An iv is {IV_BYTES} bytes, got {}.", bytes.len());
        }
        let mut prefix = [0u8; IV_BYTES];
        prefix.copy_from_slice(&bytes);
        Ok(Self {
            key: *chunk_key,
            prefix,
        })
    }

    /// Encrypts or decrypts `bytes` in place as the stretch starting at `offset` in the chunk.
    pub fn apply(&self, bytes: &mut [u8], offset: u64) {
        let mut iv = [0u8; 16];
        iv[..IV_BYTES].copy_from_slice(&self.prefix);
        let mut cipher = Aes256Ctr::new_from_slices(&self.key, &iv).expect("key and iv lengths");
        cipher.seek(offset);
        cipher.apply_keystream(bytes);
    }
}

/// The fields the seal covers, in one fixed order, never a re-serialization of the parsed
/// object: an object's serialization depends on the key order of a file a person can edit.
pub fn additional_data(raw: &Value) -> Vec<u8> {
    let field = |name: &str| raw.get(name).cloned().unwrap_or(Value::Null);
    let enc = raw.get("enc").cloned().unwrap_or(Value::Null);
    let enc_field = |name: &str| enc.get(name).cloned().unwrap_or(Value::Null);
    let chunks: Vec<Value> = raw
        .get("chunks")
        .and_then(|c| c.as_array())
        .map(|list| {
            list.iter()
                .map(|c| {
                    let f = |name: &str| c.get(name).cloned().unwrap_or(Value::Null);
                    json!([f("i"), f("msgId"), f("size"), f("sha256"), f("iv")])
                })
                .collect()
        })
        .unwrap_or_default();

    let data = json!([
        "telstore-enc-v2",
        field("id"),
        field("name"),
        field("size"),
        field("chunkSize"),
        field("createdAt"),
        field("note"),
        enc_field("salt"),
        enc_field("hint"),
        chunks,
    ]);
    serde_json::to_vec(&data).expect("json")
}

fn gcm(key: &[u8; KEY_BYTES]) -> Aes256Gcm {
    <Aes256Gcm as KeyInit>::new_from_slice(key).expect("32-byte key")
}

/// AES-256-GCM returning nonce, tag and body separately, the order both formats store them in.
pub fn gcm_seal(
    key: &[u8; KEY_BYTES],
    nonce: &[u8; NONCE_BYTES],
    aad: &[u8],
    plain: &[u8],
) -> (Vec<u8>, Vec<u8>) {
    let nonce = Nonce::<Aes256Gcm>::try_from(&nonce[..]).expect("12-byte nonce");
    let mut out = gcm(key)
        .encrypt(&nonce, Payload { msg: plain, aad })
        .expect("gcm encrypt");
    let tag = out.split_off(out.len() - TAG_BYTES);
    (out, tag)
}

/// None when the tag fails.
pub fn gcm_open(
    key: &[u8; KEY_BYTES],
    nonce: &[u8],
    tag: &[u8],
    aad: &[u8],
    body: &[u8],
) -> Option<Vec<u8>> {
    let nonce = Nonce::<Aes256Gcm>::try_from(nonce).ok()?;
    let mut joined = Vec::with_capacity(body.len() + tag.len());
    joined.extend_from_slice(body);
    joined.extend_from_slice(tag);
    gcm(key).decrypt(&nonce, Payload { msg: &joined, aad }).ok()
}

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    rand::fill(&mut out[..]);
    out
}

/// Seals the plaintext hashes into a built manifest, returning it with `enc.sealed` set.
pub fn seal_manifest(manifest: &Value, keys: &Keys, plain_sha256: &[String]) -> Value {
    let nonce = random_bytes::<NONCE_BYTES>();
    let plain = serde_json::to_vec(&json!({ "plainSha256": plain_sha256 })).expect("json");
    let (body, tag) = gcm_seal(
        &keys.manifest_key,
        &nonce,
        &additional_data(manifest),
        &plain,
    );

    let mut sealed = Vec::with_capacity(NONCE_BYTES + TAG_BYTES + body.len());
    sealed.extend_from_slice(&nonce);
    sealed.extend_from_slice(&tag);
    sealed.extend_from_slice(&body);

    use base64::Engine;
    let mut out = manifest.clone();
    if let Some(enc) = out.get_mut("enc").and_then(|e| e.as_object_mut()) {
        enc.insert(
            "sealed".into(),
            Value::from(base64::engine::general_purpose::STANDARD.encode(sealed)),
        );
    }
    out
}

pub struct Opened {
    pub keys: Keys,
    pub plain_sha256: Vec<String>,
}

/// Lenient base64, the way Node's `Buffer.from(text, 'base64')` reads: characters outside the
/// alphabet are skipped and padding is optional.
pub fn decode_base64_lenient(text: &str) -> Vec<u8> {
    use base64::Engine;
    let cleaned: String = text
        .chars()
        .map(|c| match c {
            '-' => '+',
            '_' => '/',
            other => other,
        })
        .take_while(|c| *c != '=')
        .filter(|c| c.is_ascii_alphanumeric() || *c == '+' || *c == '/')
        .collect();
    let usable = match cleaned.len() % 4 {
        1 => &cleaned[..cleaned.len() - 1],
        _ => &cleaned[..],
    };
    base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(usable)
        .unwrap_or_default()
}

/// Opens an encrypted manifest's seal. None when the tag fails — a wrong password or an
/// altered manifest, which encryption cannot tell apart.
pub fn open_manifest(manifest: &Manifest, password: &str) -> Result<Option<Opened>> {
    let enc = manifest.enc.as_ref().expect("encrypted manifest");
    let keys = derive_keys(password, &enc.salt)?;
    let sealed = decode_base64_lenient(&enc.sealed);

    if sealed.len() <= NONCE_BYTES + TAG_BYTES {
        return Ok(None);
    }

    let Some(text) = gcm_open(
        &keys.manifest_key,
        &sealed[..NONCE_BYTES],
        &sealed[NONCE_BYTES..NONCE_BYTES + TAG_BYTES],
        &additional_data(&manifest.raw),
        &sealed[NONCE_BYTES + TAG_BYTES..],
    ) else {
        return Ok(None);
    };

    let inside: Option<Value> = serde_json::from_slice(&text).ok();
    let hashes = inside
        .as_ref()
        .and_then(|v| v.get("plainSha256"))
        .and_then(|v| v.as_array());

    let valid = hashes.is_some_and(|list| {
        list.len() == manifest.chunks.len()
            && list
                .iter()
                .all(|h| h.as_str().is_some_and(|s| is_hex(s, 64)))
    });

    if !valid {
        bail!(
            "The manifest of {} opened, but what is sealed inside it is not what telstore writes. Refusing \
             to restore from it.",
            manifest.id()
        );
    }

    let plain_sha256 = hashes
        .unwrap()
        .iter()
        .map(|h| h.as_str().unwrap().to_string())
        .collect();
    Ok(Some(Opened { keys, plain_sha256 }))
}

fn read_fully(file: &mut std::fs::File, buffer: &mut [u8], position: u64) -> Result<()> {
    file.seek(SeekFrom::Start(position))?;
    let mut filled = 0;
    while filled < buffer.len() {
        let n = file.read(&mut buffer[filled..])?;
        if n == 0 {
            bail!(
                "Short read: needed {} bytes at offset {position} but the file ended.",
                buffer.len()
            );
        }
        filled += n;
    }
    Ok(())
}

fn write_fully(file: &mut std::fs::File, buffer: &[u8], position: u64) -> Result<()> {
    file.seek(SeekFrom::Start(position))?;
    let mut written = 0;
    while written < buffer.len() {
        let n = file.write(&buffer[written..])?;
        if n == 0 {
            bail!(
                "Short write: {} bytes at offset {} would not go to disk.",
                buffer.len() - written,
                position + written as u64
            );
        }
        written += n;
    }
    Ok(())
}

/// Reads a range holding a verified chunk's ciphertext, writes its plaintext back over it, and
/// hashes the plaintext on the way. Called only after the ciphertext sha256 has matched.
pub fn decrypt_in_place(
    file: &mut std::fs::File,
    offset: u64,
    length: u64,
    cipher: &ChunkCipher,
) -> Result<String> {
    let mut hash = Sha256::new();
    let mut buffer = vec![0u8; IN_PLACE_BLOCK.min(length.max(1) as usize)];
    let mut at = 0u64;
    while at < length {
        let size = (IN_PLACE_BLOCK as u64).min(length - at) as usize;
        let slice = &mut buffer[..size];
        read_fully(file, slice, offset + at)?;
        cipher.apply(slice, at);
        hash.update(&*slice);
        write_fully(file, slice, offset + at)?;
        at += size as u64;
    }
    Ok(hex::encode(hash.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctr_at_any_offset_matches_a_whole_pass() {
        let keys = Keys {
            chunk_key: [7u8; 32],
            manifest_key: [9u8; 32],
        };
        let cipher = ChunkCipher::new(&keys.chunk_key, "0011223344556677").unwrap();
        let mut whole: Vec<u8> = (0..100u8).collect();
        cipher.apply(&mut whole, 0);
        let mut tail: Vec<u8> = (37..100u8).collect();
        cipher.apply(&mut tail, 37);
        assert_eq!(&whole[37..], &tail[..]);
    }

    #[test]
    fn gcm_round_trip() {
        let key = [3u8; 32];
        let nonce = [1u8; 12];
        let (body, tag) = gcm_seal(&key, &nonce, b"aad", b"hello");
        assert_eq!(
            gcm_open(&key, &nonce, &tag, b"aad", &body).unwrap(),
            b"hello"
        );
        assert!(gcm_open(&key, &nonce, &tag, b"other", &body).is_none());
    }

    #[test]
    fn lenient_base64() {
        assert_eq!(decode_base64_lenient("aGVsbG8="), b"hello");
        assert_eq!(decode_base64_lenient("aGVs bG8"), b"hello");
    }
}
