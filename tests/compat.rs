//! Everything telstore writes has to read back the same in the original Node build and in this
//! one. `node_vectors.json` was produced by the Node build (see `tests/README.md`); these tests
//! hold the Rust build to it.

use serde_json::Value;
use telstore::caption::{Card, manifest_caption};
use telstore::cipher::{ChunkCipher, derive_keys, open_manifest, password_check};
use telstore::manifest::{parse_manifest, serialize_manifest};
use telstore::token::decode_token;

fn vectors() -> Value {
    serde_json::from_str(include_str!("node_vectors.json")).unwrap()
}

#[test]
fn opens_a_token_node_sealed() {
    let v = vectors();
    // The passphrase was given to Node decomposed ("a" + combining acute); NFC makes the
    // composed spelling open it too.
    let bundle = decode_token(v["token"].as_str().unwrap(), "p\u{e1}ss phrase").unwrap();
    assert_eq!(bundle.api_id, 123);
    assert_eq!(bundle.api_hash, "hash");
    assert_eq!(bundle.session, "1abc");
    assert_eq!(bundle.settings.unwrap()["chat"], "me");
}

#[test]
fn derives_the_same_keys() {
    let v = vectors();
    let keys = derive_keys("caf\u{e9}", "00112233445566778899aabbccddeeff").unwrap();
    assert_eq!(hex::encode(keys.chunk_key), v["chunkKey"]);
    assert_eq!(hex::encode(keys.manifest_key), v["manifestKey"]);
    assert_eq!(password_check(&keys), v["check"]);

    let mut bytes = b"hello world, telstore!".to_vec();
    ChunkCipher::new(&keys.chunk_key, "0102030405060708")
        .unwrap()
        .apply(&mut bytes, 13);
    assert_eq!(hex::encode(bytes), v["ctr"]);
}

#[test]
fn opens_a_manifest_node_sealed_and_writes_the_same_bytes() {
    let v = vectors();
    let text = v["manifest"].as_str().unwrap();
    let manifest = parse_manifest(text.as_bytes()).unwrap();
    assert!(manifest.is_encrypted());

    let opened = open_manifest(&manifest, "cafe\u{301}").unwrap().unwrap();
    assert_eq!(opened.plain_sha256, vec!["c".repeat(64), "d".repeat(64)]);
    assert!(open_manifest(&manifest, "wrong").unwrap().is_none());

    // Serializing what was parsed gives back the file Node wrote, byte for byte.
    assert_eq!(
        String::from_utf8(serialize_manifest(&manifest.raw)).unwrap(),
        text
    );
}

#[test]
fn writes_the_same_card() {
    let v = vectors();
    let caption = manifest_caption(&Card {
        id: "telstore-20260905-7f3a91",
        name: "a \"b\".tar",
        size: 1280,
        chunks: 1,
        created_at: "2026-09-05T10:00:00.000Z",
        note: Some("nöte"),
        encrypted: true,
        hint: Some("the usual"),
    });
    // The one deliberate difference: the restore line names `telstore`, not `npx telstore`.
    assert_eq!(
        caption,
        v["caption"]
            .as_str()
            .unwrap()
            .replace("npx telstore", "telstore")
    );
}
