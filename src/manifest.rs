//! The manifest: the one file that says how a backup's chunks become the original bytes.
//!
//! A manifest comes off a chat or out of somebody's Downloads folder, so nothing in it is
//! trusted. `parse_manifest` validates the chunk *layout*, not just the total — a correct sum
//! with individually wrong chunk sizes yields a file with a hole while every per-chunk sha256
//! still matches.

use anyhow::{Result, bail};
use serde_json::{Map, Value};

use crate::caption::{MAX_HINT_LENGTH, has_control_character};
use crate::chunking::count_chunks;
use crate::js::{describe_kind, len16, safe_integer, stringify, value_string};

pub const MANIFEST_VERSION: i64 = 1;

/// An encrypted backup's manifest, and only that. The bump is what stops an older telstore
/// restoring ciphertext as the file with every check passing.
pub const ENCRYPTED_MANIFEST_VERSION: i64 = 2;

pub fn is_hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn new_backup_id() -> String {
    let now = crate::js::now_ms();
    let (y, m, d) = crate::js::civil_from_days(now.div_euclid(86_400_000));
    let mut bytes = [0u8; 3];
    rand::fill(&mut bytes);
    format!("telstore-{y:04}{m:02}{d:02}-{}", hex::encode(bytes))
}

/// The day a backup id carries, as the UTC second that day began, or None for anything that
/// is not a real day.
pub fn backup_id_day(id: &str) -> Option<i64> {
    let rest = id.strip_prefix("telstore-")?;
    let (date, tail) = rest.split_once('-')?;
    if date.len() != 8 || !date.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if tail.is_empty()
        || !tail
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    let year: i64 = date[0..4].parse().ok()?;
    let month: u32 = date[4..6].parse().ok()?;
    let day: u32 = date[6..8].parse().ok()?;
    if !(1..=12).contains(&month) || day == 0 {
        return None;
    }
    let days = crate::js::days_from_civil(year, month, day);
    let (y, m, d) = crate::js::civil_from_days(days);
    if (y, m, d) != (year, month, day) {
        return None;
    }
    Some(days * 86_400)
}

const CHUNK_INFIX: &str = ".part";

pub fn chunk_file_name(id: &str, i: u64) -> String {
    format!("{id}{CHUNK_INFIX}{:04}", i + 1)
}

/// Whether a document is a chunk of this backup, decided by the file name telstore wrote.
pub fn is_chunk_file_name(id: &str, file_name: Option<&str>) -> bool {
    let Some(name) = file_name else { return false };
    let prefix = format!("{id}{CHUNK_INFIX}");
    match name.strip_prefix(&prefix) {
        Some(number) => !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()),
        None => false,
    }
}

pub const MANIFEST_SUFFIX: &str = ".manifest.json";

pub fn manifest_file_name(id: &str) -> String {
    format!("{id}{MANIFEST_SUFFIX}")
}

/// `path.basename` of a name that came off a chat, refusing the few that would point outside
/// the current directory.
pub fn safe_out_name(name: Option<&Value>) -> Result<String> {
    let text = match name {
        None | Some(Value::Null) => String::new(),
        Some(v) => value_string(v),
    };
    let base = js_basename(&text);

    if base.is_empty() || base == "." || base == ".." {
        bail!(
            "The name in the manifest (\"{}\") cannot be used as a file name. \
             Run again with --out <path> to choose where to write.",
            match name {
                None => "undefined".to_string(),
                Some(Value::Null) => "null".to_string(),
                Some(v) => value_string(v),
            }
        );
    }

    Ok(base)
}

/// Node's POSIX `path.basename`: trailing slashes ignored, the last segment returned.
pub fn js_basename(text: &str) -> String {
    let trimmed = text.trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    trimmed.rsplit('/').next().unwrap_or("").to_string()
}

#[derive(Debug, Clone)]
pub struct ChunkEntry {
    pub i: u64,
    pub msg_id: Value,
    pub size: u64,
    pub sha256: String,
    pub iv: Option<String>,
}

pub struct NewManifest<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub size: u64,
    pub chunk_size: u64,
    pub created_at: String,
    pub note: Option<&'a str>,
    /// `{ salt, hint? }` for an encrypted backup.
    pub enc: Option<Map<String, Value>>,
    pub chunks: Vec<ChunkEntry>,
}

/// The manifest as telstore writes it. Field order is part of the format: a plain backup's
/// manifest has to be the same bytes an older build wrote.
pub fn build_manifest(m: NewManifest) -> Value {
    let encrypted = m.enc.is_some();
    let mut out = Map::new();
    out.insert(
        "v".into(),
        Value::from(if encrypted {
            ENCRYPTED_MANIFEST_VERSION
        } else {
            MANIFEST_VERSION
        }),
    );
    out.insert("id".into(), Value::from(m.id));
    out.insert("name".into(), Value::from(m.name));
    out.insert("size".into(), Value::from(m.size));
    out.insert("chunkSize".into(), Value::from(m.chunk_size));
    out.insert("createdAt".into(), Value::from(m.created_at));
    if let Some(note) = m.note.filter(|n| !n.is_empty()) {
        out.insert("note".into(), Value::from(note));
    }
    if let Some(enc) = &m.enc {
        out.insert("enc".into(), Value::Object(enc.clone()));
    }
    let mut chunks = m.chunks;
    chunks.sort_by_key(|c| c.i);
    let list = chunks
        .into_iter()
        .map(|c| {
            let mut entry = Map::new();
            entry.insert("i".into(), Value::from(c.i));
            entry.insert("msgId".into(), c.msg_id);
            entry.insert("size".into(), Value::from(c.size));
            entry.insert("sha256".into(), Value::from(c.sha256));
            if encrypted {
                entry.insert("iv".into(), c.iv.map(Value::from).unwrap_or(Value::Null));
            }
            Value::Object(entry)
        })
        .collect();
    out.insert("chunks".into(), Value::Array(list));
    Value::Object(out)
}

pub fn serialize_manifest(manifest: &Value) -> Vec<u8> {
    crate::js::pretty(manifest).into_bytes()
}

/// `parse_manifest`'s front door on its own, so delete can read a body without the layout
/// checks behind it.
pub fn parse_manifest_json(bytes: &[u8]) -> Result<Value> {
    let text = String::from_utf8_lossy(bytes);
    serde_json::from_str(&text)
        .map_err(|_| anyhow::anyhow!("Cannot read manifest: content is not valid JSON."))
}

/// The message ids a manifest names, every one checked before a single message is removed.
pub fn manifest_message_ids(manifest: &Value) -> Result<Vec<i64>> {
    let chunks = match manifest.get("chunks") {
        Some(Value::Array(list)) if !list.is_empty() => list,
        _ => bail!("Manifest has no chunk list, so it cannot say which messages to remove."),
    };

    chunks
        .iter()
        .enumerate()
        .map(|(index, chunk)| {
            let raw = chunk.get("msgId");
            match safe_integer(raw) {
                Some(id) if id >= 1 => Ok(id),
                _ => bail!(
                    "Manifest gives {} as the message id of chunk {}, which is not a message id. \
                     Deleting from this manifest could remove the wrong messages, so telstore is \
                     not deleting anything.",
                    stringify(raw),
                    index + 1
                ),
            }
        })
        .collect()
}

#[derive(Debug, Clone)]
pub struct Encryption {
    pub salt: String,
    pub hint: Option<String>,
    pub sealed: String,
}

#[derive(Debug, Clone)]
pub struct ManifestChunk {
    pub i: u64,
    pub msg_id: Value,
    pub size: u64,
    pub sha256: Value,
    pub iv: Option<String>,
}

impl ManifestChunk {
    /// The message id when it is one; anything else names no message at all.
    pub fn msg_id(&self) -> Option<i32> {
        safe_integer(Some(&self.msg_id))
            .and_then(|n| i32::try_from(n).ok())
            .filter(|n| *n > 0)
    }

    pub fn msg_id_text(&self) -> String {
        value_string(&self.msg_id)
    }

    pub fn sha256_matches(&self, digest: &str) -> bool {
        self.sha256.as_str() == Some(digest)
    }
}

/// A manifest that passed every check. `raw` is kept because the encrypted seal covers the
/// fields exactly as they were written.
#[derive(Debug, Clone)]
pub struct Manifest {
    pub raw: Value,
    pub v: i64,
    pub size: u64,
    pub chunk_size: u64,
    pub chunks: Vec<ManifestChunk>,
    pub enc: Option<Encryption>,
}

impl Manifest {
    pub fn id(&self) -> String {
        self.raw
            .get("id")
            .map(value_string)
            .unwrap_or_else(|| "undefined".into())
    }

    pub fn id_value(&self) -> Option<&Value> {
        self.raw.get("id")
    }

    pub fn name_value(&self) -> Option<&Value> {
        self.raw.get("name")
    }

    pub fn name(&self) -> String {
        self.raw
            .get("name")
            .map(value_string)
            .unwrap_or_else(|| "undefined".into())
    }

    pub fn is_encrypted(&self) -> bool {
        self.v == ENCRYPTED_MANIFEST_VERSION
    }
}

fn check_encryption(manifest: &Value, chunks: &[Value]) -> Result<Encryption> {
    let enc = match manifest.get("enc") {
        Some(Value::Object(map)) => map,
        _ => bail!("Manifest is version 2, which is encrypted, but carries no encryption details."),
    };

    let salt = match enc.get("salt") {
        Some(Value::String(s)) if is_hex(s, 32) => s.clone(),
        other => bail!(
            "Manifest records {} as its salt, which is not 32 hex characters.",
            stringify(other)
        ),
    };

    let hint = match enc.get("hint") {
        None => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(other) => bail!(
            "Manifest records a hint of {}, which is not text.",
            stringify(Some(other))
        ),
    };

    if let Some(hint) = &hint {
        let length = len16(hint);
        if length > MAX_HINT_LENGTH {
            bail!(
                "Manifest records a hint of {length} characters, and telstore never writes one \
                 longer than {MAX_HINT_LENGTH}."
            );
        }
        if has_control_character(hint) {
            bail!(
                "Manifest records a hint carrying a control character, which telstore never writes \
                 and which would reach the terminal as an instruction rather than as text."
            );
        }
    }

    let sealed = match enc.get("sealed") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => bail!(
            "Manifest is encrypted but carries no sealed part, so nothing can check what it decrypts to."
        ),
    };

    for (index, chunk) in chunks.iter().enumerate() {
        match chunk.get("iv") {
            Some(Value::String(s)) if is_hex(s, 16) => {}
            other => bail!(
                "Manifest records {} as the iv of chunk {}, which is not 16 hex characters.",
                stringify(other),
                index + 1
            ),
        }
    }

    Ok(Encryption { salt, hint, sealed })
}

pub fn parse_manifest(bytes: &[u8]) -> Result<Manifest> {
    let manifest = parse_manifest_json(bytes)?;
    parse_manifest_value(manifest)
}

pub fn parse_manifest_value(manifest: Value) -> Result<Manifest> {
    let v = manifest.get("v");
    let version = match v.and_then(|v| v.as_f64()) {
        Some(1.0) => MANIFEST_VERSION,
        Some(2.0) => ENCRYPTED_MANIFEST_VERSION,
        _ => bail!(
            "Manifest uses version {}, this build of telstore only understands versions \
             {MANIFEST_VERSION} and {ENCRYPTED_MANIFEST_VERSION}.",
            v.map(value_string).unwrap_or_else(|| "undefined".into())
        ),
    };

    if version == MANIFEST_VERSION && manifest.get("enc").is_some() {
        bail!(
            "Manifest says version 1, which is never encrypted, and carries encryption fields anyway. \
             Restoring it as version 1 would hand over encrypted bytes as the file, so telstore is \
             not reading it."
        );
    }

    let chunks = match manifest.get("chunks") {
        Some(Value::Array(list)) if !list.is_empty() => list.clone(),
        _ => bail!("Manifest has no chunk list."),
    };

    let size = match safe_integer(manifest.get("size")) {
        Some(n) if n >= 0 => n as u64,
        _ => bail!(
            "Manifest records a file size of {}, which is not a whole number of bytes.",
            stringify(manifest.get("size"))
        ),
    };

    if let Some(note) = manifest.get("note")
        && !note.is_string()
    {
        bail!(
            "Manifest records a note of {}, which is not text.",
            stringify(Some(note))
        );
    }

    let chunk_size = match safe_integer(manifest.get("chunkSize")) {
        Some(n) if n >= 1 => n as u64,
        _ => bail!(
            "Manifest records a chunk size of {}, which is not a whole number of bytes above zero.",
            stringify(manifest.get("chunkSize"))
        ),
    };

    let mut parsed = Vec::with_capacity(chunks.len());

    for (index, chunk) in chunks.iter().enumerate() {
        if !chunk.is_object() {
            bail!(
                "Manifest entry for chunk {} is not an object: {}.",
                index + 1,
                stringify(Some(chunk))
            );
        }

        let chunk_bytes = match safe_integer(chunk.get("size")) {
            Some(n) if n >= 0 => n as u64,
            _ => bail!(
                "Manifest records {} bytes for chunk {}, which is not a whole number of bytes.",
                stringify(chunk.get("size")),
                index + 1
            ),
        };

        let i_matches = chunk.get("i").and_then(|i| i.as_f64()) == Some(index as f64);
        if !i_matches {
            bail!("Manifest is missing chunk {index}: the chunk list is not contiguous.");
        }

        parsed.push(ManifestChunk {
            i: index as u64,
            msg_id: chunk.get("msgId").cloned().unwrap_or(Value::Null),
            size: chunk_bytes,
            sha256: chunk.get("sha256").cloned().unwrap_or(Value::Null),
            iv: chunk.get("iv").and_then(|v| v.as_str()).map(str::to_string),
        });
    }

    let enc = if version == ENCRYPTED_MANIFEST_VERSION {
        Some(check_encryption(&manifest, &chunks)?)
    } else {
        None
    };

    let expected = count_chunks(size, chunk_size);
    if parsed.len() as u64 != expected {
        bail!(
            "Manifest is missing {} chunk(s).",
            expected as i64 - parsed.len() as i64
        );
    }

    let total: u64 = parsed.iter().map(|c| c.size).sum();
    if total != size {
        bail!("Chunk sizes add up to {total}, but the manifest records a file size of {size}.");
    }

    for (index, chunk) in parsed.iter().enumerate() {
        let expected = chunk_size.min(size - index as u64 * chunk_size);
        if chunk.size != expected {
            bail!(
                "Manifest records {} bytes for chunk {}, but a layout of {chunk_size} bytes per chunk \
                 requires {expected} bytes. This manifest describes the wrong chunk positions; restoring \
                 it would produce a corrupt file.",
                chunk.size,
                index + 1
            );
        }
    }

    Ok(Manifest {
        raw: manifest,
        v: version,
        size,
        chunk_size,
        chunks: parsed,
        enc,
    })
}

/// What `describe_kind` says about a value, for the few messages that need it.
pub fn kind_of(value: Option<&Value>) -> &'static str {
    describe_kind(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn chunk(i: u64, size: u64) -> ChunkEntry {
        ChunkEntry {
            i,
            msg_id: Value::from(100 + i),
            size,
            sha256: "ab".repeat(32),
            iv: None,
        }
    }

    #[test]
    fn builds_the_same_bytes_as_javascript() {
        let manifest = build_manifest(NewManifest {
            id: "telstore-20260905-7f3a91",
            name: "a.tar",
            size: 10,
            chunk_size: 6,
            created_at: "2026-09-05T00:00:00.000Z".into(),
            note: None,
            enc: None,
            chunks: vec![chunk(1, 4), chunk(0, 6)],
        });
        let text = String::from_utf8(serialize_manifest(&manifest)).unwrap();
        assert!(text.starts_with(
            "{\n  \"v\": 1,\n  \"id\": \"telstore-20260905-7f3a91\",\n  \"name\": \"a.tar\""
        ));
        assert!(text.ends_with("}\n"));
        let parsed = parse_manifest(text.as_bytes()).unwrap();
        assert_eq!(parsed.chunks.len(), 2);
        assert_eq!(parsed.chunks[0].msg_id(), Some(100));
    }

    #[test]
    fn refuses_a_bad_layout() {
        let bad = json!({"v":1,"id":"x","name":"a","size":10,"chunkSize":6,"createdAt":"",
            "chunks":[{"i":0,"msgId":1,"size":4,"sha256":"a"},{"i":1,"msgId":2,"size":6,"sha256":"b"}]});
        let err = parse_manifest(bad.to_string().as_bytes())
            .unwrap_err()
            .to_string();
        assert!(err.contains("requires 6 bytes"), "{err}");

        let string_size = json!({"v":1,"size":"10","chunkSize":6,"chunks":[{"i":0}]});
        let err = parse_manifest(string_size.to_string().as_bytes())
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "Manifest records a file size of \"10\", which is not a whole number of bytes."
        );

        let v3 = json!({"v":3,"chunks":[]});
        assert!(
            parse_manifest(v3.to_string().as_bytes())
                .unwrap_err()
                .to_string()
                .contains("version 3")
        );
    }

    #[test]
    fn ids_and_names() {
        assert_eq!(chunk_file_name("x", 0), "x.part0001");
        assert!(is_chunk_file_name("x", Some("x.part0012")));
        assert!(!is_chunk_file_name("x", Some("x.partial")));
        assert!(!is_chunk_file_name("x", Some("x.part")));
        assert_eq!(
            backup_id_day("telstore-20260905-7f3a91"),
            Some(1_788_566_400)
        );
        assert_eq!(backup_id_day("telstore-20269999-7f3a91"), None);
        assert_eq!(backup_id_day("telstore-20260230-ab"), None);
        assert!(safe_out_name(Some(&json!(".."))).is_err());
        assert_eq!(safe_out_name(Some(&json!("../../x"))).unwrap(), "x");
        let id = new_backup_id();
        assert!(id.starts_with("telstore-") && id.len() == "telstore-20260905-7f3a91".len());
    }
}
