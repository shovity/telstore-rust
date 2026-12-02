//! restore, restore into a command, and join: driven end to end against a FakeTelegram and
//! temporary directories.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use telstore::cipher::{ChunkCipher, Keys, derive_keys, new_iv, new_salt, seal_manifest};
use telstore::cli::Options;
use telstore::commands::join::run_join_in;
use telstore::commands::restore::{run_restore, run_restores_in};
use telstore::commands::restore_stream::run_restore_stream;
use telstore::commands::{Captured, Deps, test_deps};
use telstore::fake::FakeTelegram;
use telstore::manifest::{
    ChunkEntry, NewManifest, build_manifest, chunk_file_name, manifest_file_name,
    serialize_manifest,
};

const CHAT: &str = "me";

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn temp_dir(name: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("telstore-{name}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn content(len: usize, seed: u32) -> Vec<u8> {
    (0..len as u32)
        .map(|n| (n.wrapping_mul(31).wrapping_add(seed * 7) % 251) as u8)
        .collect()
}

struct Backup {
    content: Vec<u8>,
    manifest: Value,
    /// The chunk bytes as they sit in the chat (ciphertext for an encrypted backup).
    chunks: Vec<Vec<u8>>,
}

struct Spec<'a> {
    id: &'a str,
    name: &'a str,
    content: Vec<u8>,
    chunk_size: usize,
    password: Option<&'a str>,
    hint: Option<&'a str>,
}

impl<'a> Spec<'a> {
    fn plain(id: &'a str, content: Vec<u8>, chunk_size: usize) -> Self {
        Spec {
            id,
            name: "photos.tar",
            content,
            chunk_size,
            password: None,
            hint: None,
        }
    }
}

/// A backup's chunks as they go to the chat, before any message id is known.
struct Prepared {
    keys: Option<Keys>,
    salt: String,
    chunks: Vec<Vec<u8>>,
    ivs: Vec<Option<String>>,
    plain: Vec<String>,
}

fn prepare(spec: &Spec) -> Prepared {
    let salt = new_salt();
    let keys = spec.password.map(|p| derive_keys(p, &salt).unwrap());
    let mut prepared = Prepared {
        keys,
        salt,
        chunks: Vec::new(),
        ivs: Vec::new(),
        plain: Vec::new(),
    };

    for piece in spec.content.chunks(spec.chunk_size) {
        let mut bytes = piece.to_vec();
        let mut iv = None;
        if let Some(keys) = &prepared.keys {
            let fresh = new_iv();
            ChunkCipher::new(&keys.chunk_key, &fresh)
                .unwrap()
                .apply(&mut bytes, 0);
            iv = Some(fresh);
            prepared.plain.push(sha256(piece));
        }
        prepared.ivs.push(iv);
        prepared.chunks.push(bytes);
    }
    prepared
}

/// The manifest over prepared chunks posted as `msg_ids` (missing ids are 0), sealed when
/// encrypted — the seal covers the message ids, so they have to be known first.
fn finish(spec: &Spec, prepared: &Prepared, msg_ids: &[i32]) -> Backup {
    let entries = prepared
        .chunks
        .iter()
        .enumerate()
        .map(|(i, bytes)| ChunkEntry {
            i: i as u64,
            msg_id: Value::from(msg_ids.get(i).copied().unwrap_or(0)),
            size: bytes.len() as u64,
            sha256: sha256(bytes),
            iv: prepared.ivs[i].clone(),
        })
        .collect();

    let enc = prepared.keys.as_ref().map(|_| {
        let mut enc = Map::new();
        enc.insert("salt".into(), Value::from(prepared.salt.clone()));
        if let Some(hint) = spec.hint {
            enc.insert("hint".into(), Value::from(hint));
        }
        enc
    });

    let mut manifest = build_manifest(NewManifest {
        id: spec.id,
        name: spec.name,
        size: spec.content.len() as u64,
        chunk_size: spec.chunk_size as u64,
        created_at: "2026-09-05T00:00:00.000Z".into(),
        note: None,
        enc,
        chunks: entries,
    });
    if let Some(keys) = &prepared.keys {
        manifest = seal_manifest(&manifest, keys, &prepared.plain);
    }

    Backup {
        content: spec.content.clone(),
        manifest,
        chunks: prepared.chunks.clone(),
    }
}

fn post_manifest(fake: &FakeTelegram, id: &str, manifest: &Value) {
    fake.post(
        CHAT,
        Some(&manifest_file_name(id)),
        &format!("#telstore {id}"),
        Some(serialize_manifest(manifest)),
    );
}

/// Posts a backup to the fake chat: chunks first, then the manifest built from their ids.
/// `alter` gets the manifest before it is posted.
fn post(fake: &FakeTelegram, spec: &Spec, alter: impl FnOnce(&mut Value)) -> Backup {
    let prepared = prepare(spec);
    let ids: Vec<i32> = prepared
        .chunks
        .iter()
        .enumerate()
        .map(|(i, bytes)| {
            fake.post(
                CHAT,
                Some(&chunk_file_name(spec.id, i as u64)),
                "",
                Some(bytes.clone()),
            )
        })
        .collect();
    let mut backup = finish(spec, &prepared, &ids);
    alter(&mut backup.manifest);
    post_manifest(fake, spec.id, &backup.manifest);
    backup
}

fn workspace(fake: &FakeTelegram, answers: &[&str]) -> (PathBuf, Deps, Captured) {
    let dir = temp_dir("restore");
    let config_dir = dir.join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.json"),
        r#"{"session":"s","apiId":1,"apiHash":"h"}"#,
    )
    .unwrap();
    let (deps, captured) = test_deps(
        config_dir,
        fake.client(),
        answers.iter().map(|a| a.to_string()).collect(),
    );
    (dir, deps, captured)
}

fn options(out: Option<&Path>) -> Options {
    Options {
        chat: Some(CHAT.into()),
        out: out.map(|p| p.to_string_lossy().into_owned()),
        ..Default::default()
    }
}

fn restore_records(deps: &Deps) -> usize {
    telstore::state::list_restores(&deps.config_dir)
        .unwrap()
        .len()
}

fn downloads(fake: &FakeTelegram) -> usize {
    fake.calls()
        .iter()
        .filter(|c| c.starts_with("messages"))
        .count()
}

const ID: &str = "telstore-20260905-7f3a91";
const ID2: &str = "telstore-20260905-0b1c2d";

// --- restore -------------------------------------------------------------------------------

#[tokio::test]
async fn reassembles_the_original_file_exactly() {
    let fake = FakeTelegram::new();
    let backup = post(&fake, &Spec::plain(ID, content(2500, 1), 1000), |_| {});
    let (dir, deps, captured) = workspace(&fake, &[]);
    let out = dir.join("out.tar");

    let restored = run_restore(ID, &options(Some(&out)), &dir, &deps)
        .await
        .unwrap();

    assert_eq!(restored.path, out);
    assert_eq!(std::fs::read(&out).unwrap(), backup.content);
    assert!(!dir.join("out.tar.partial").exists());
    assert_eq!(restore_records(&deps), 0);
    assert!(captured.out().contains(&format!("Backup {ID}")));
    assert!(captured.out().contains("Done. Wrote 2.4 KB to"));
}

#[tokio::test]
async fn without_out_it_uses_the_manifest_name_in_the_working_directory() {
    let fake = FakeTelegram::new();
    let backup = post(
        &fake,
        &Spec {
            name: "../../etc/evil.tar",
            ..Spec::plain(ID, content(1200, 2), 1000)
        },
        |_| {},
    );
    let (dir, deps, _) = workspace(&fake, &[]);

    run_restore(ID, &options(None), &dir, &deps).await.unwrap();

    assert_eq!(std::fs::read(dir.join("evil.tar")).unwrap(), backup.content);
}

#[tokio::test]
async fn a_missing_manifest_names_the_backup_id() {
    let fake = FakeTelegram::new();
    let (dir, deps, _) = workspace(&fake, &[]);
    let err = run_restore(ID, &options(Some(&dir.join("o"))), &dir, &deps)
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        format!(
            "No manifest found for {ID} in me. Check the backup id, or use --chat to point at the right chat."
        )
    );
}

#[tokio::test]
async fn a_missing_chunk_stops_and_names_which_one() {
    let fake = FakeTelegram::new();
    post(&fake, &Spec::plain(ID, content(2500, 1), 1000), |m| {
        m["chunks"][1]["msgId"] = json!(9999)
    });
    let (dir, deps, _) = workspace(&fake, &[]);
    let err = run_restore(ID, &options(Some(&dir.join("o"))), &dir, &deps)
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "Missing chunk 2/3: message 9999 is no longer in me. This backup cannot be restored."
    );
}

#[tokio::test]
async fn a_sha256_mismatch_errors_and_keeps_the_partial() {
    let fake = FakeTelegram::new();
    post(&fake, &Spec::plain(ID, content(2500, 1), 1000), |m| {
        m["chunks"][1]["sha256"] = json!("0".repeat(64))
    });
    let (dir, deps, _) = workspace(&fake, &[]);
    let out = dir.join("out.tar");

    let err = run_restore(ID, &options(Some(&out)), &dir, &deps)
        .await
        .unwrap_err();

    assert_eq!(
        err.to_string(),
        format!(
            "Chunk 2 has a sha256 that does not match the manifest. The download is kept at {}.partial for inspection.",
            out.display()
        )
    );
    assert!(dir.join("out.tar.partial").exists());
    assert!(!out.exists());
    // The signpost stays for `status`, and says only the first chunk is done.
    let records = telstore::state::list_restores(&deps.config_dir).unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].record["done"], 1);
}

#[tokio::test]
async fn an_existing_target_is_not_overwritten_unless_confirmed() {
    let fake = FakeTelegram::new();
    let backup = post(&fake, &Spec::plain(ID, content(1500, 3), 1000), |_| {});
    let (dir, deps, _) = workspace(&fake, &["n", "y"]);
    let out = dir.join("out.tar");
    std::fs::write(&out, b"keep me").unwrap();

    let err = run_restore(ID, &options(Some(&out)), &dir, &deps)
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "Cancelled on request.");
    assert_eq!(std::fs::read(&out).unwrap(), b"keep me");
    assert!(!dir.join("out.tar.partial").exists());

    run_restore(ID, &options(Some(&out)), &dir, &deps)
        .await
        .unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), backup.content);
}

#[tokio::test]
async fn resumes_from_a_partial_holding_the_first_chunks() {
    let fake = FakeTelegram::new();
    let backup = post(&fake, &Spec::plain(ID, content(2500, 4), 1000), |_| {});
    let (dir, deps, captured) = workspace(&fake, &[]);
    let out = dir.join("out.tar");

    // Chunk 1 is right, chunk 2 is damaged, chunk 3 happens to be right but comes after a gap.
    let mut partial = backup.content.clone();
    partial[1500] ^= 0xff;
    std::fs::write(dir.join("out.tar.partial"), &partial).unwrap();

    run_restore(ID, &options(Some(&out)), &dir, &deps)
        .await
        .unwrap();

    assert_eq!(std::fs::read(&out).unwrap(), backup.content);
    let text = captured.out();
    assert!(text.contains("Chunk 1/3 already restored, skipping."));
    assert!(!text.contains("Chunk 2/3 already restored"));
    assert!(!text.contains("Chunk 3/3 already restored"));
    // Two chunk lookups: chunks 2 and 3 were downloaded again, chunk 1 was not.
    assert_eq!(downloads(&fake), 2);
}

#[tokio::test]
async fn a_partial_matching_nothing_starts_over() {
    let fake = FakeTelegram::new();
    let backup = post(&fake, &Spec::plain(ID, content(2500, 5), 1000), |_| {});
    let (dir, deps, captured) = workspace(&fake, &[]);
    let out = dir.join("out.tar");
    std::fs::write(dir.join("out.tar.partial"), vec![7u8; 4000]).unwrap();

    run_restore(ID, &options(Some(&out)), &dir, &deps)
        .await
        .unwrap();

    assert_eq!(std::fs::read(&out).unwrap(), backup.content);
    assert!(
        captured
            .out()
            .contains("matches this backup, starting over.")
    );
    assert_eq!(downloads(&fake), 3);
}

#[tokio::test]
async fn a_complete_partial_is_renamed_without_downloading() {
    let fake = FakeTelegram::new();
    let backup = post(&fake, &Spec::plain(ID, content(2500, 6), 1000), |_| {});
    let (dir, deps, captured) = workspace(&fake, &[]);
    let out = dir.join("out.tar");
    std::fs::write(dir.join("out.tar.partial"), &backup.content).unwrap();

    run_restore(ID, &options(Some(&out)), &dir, &deps)
        .await
        .unwrap();

    assert_eq!(std::fs::read(&out).unwrap(), backup.content);
    assert_eq!(downloads(&fake), 0);
    // No bar at all for nothing to download.
    assert_eq!(captured.err(), "");
}

#[tokio::test]
async fn a_short_chunk_reports_the_byte_counts() {
    let fake = FakeTelegram::new();
    let spec = Spec::plain(ID, content(2500, 7), 1000);
    let prepared = prepare(&spec);
    let short = fake.post(CHAT, None, "", Some(prepared.chunks[0][..900].to_vec()));
    let rest: Vec<i32> = prepared.chunks[1..]
        .iter()
        .map(|c| fake.post(CHAT, None, "", Some(c.clone())))
        .collect();
    let backup = finish(&spec, &prepared, &[short, rest[0], rest[1]]);
    post_manifest(&fake, ID, &backup.manifest);
    let (dir, deps, _) = workspace(&fake, &[]);

    let err = run_restore(ID, &options(Some(&dir.join("o"))), &dir, &deps)
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "Chunk 1 has 900 bytes, the manifest records 1000 bytes — mismatch."
    );
}

// --- batches -------------------------------------------------------------------------------

#[tokio::test]
async fn every_id_becomes_its_own_file_and_a_failure_does_not_stop_the_rest() {
    let fake = FakeTelegram::new();
    let a = post(
        &fake,
        &Spec {
            name: "a.tar",
            ..Spec::plain(ID, content(1500, 8), 1000)
        },
        |_| {},
    );
    let b = post(
        &fake,
        &Spec {
            name: "b.tar",
            ..Spec::plain(ID2, content(700, 9), 1000)
        },
        |_| {},
    );
    let (dir, deps, captured) = workspace(&fake, &[]);
    let missing = "telstore-20260905-ffffff".to_string();

    let batch = run_restores_in(
        &[ID.into(), missing.clone(), ID2.into()],
        &options(None),
        &dir,
        &deps,
    )
    .await
    .unwrap();

    assert_eq!(batch.failed, 1);
    assert_eq!(std::fs::read(dir.join("a.tar")).unwrap(), a.content);
    assert_eq!(std::fs::read(dir.join("b.tar")).unwrap(), b.content);
    assert!(captured.err().contains(&format!(
        "\n{missing} failed: No manifest found for {missing}"
    )));
    let out = captured.out();
    assert!(out.contains(&format!("[1/3] {ID}")));
    assert!(out.contains("3 backups: 2 restored, 1 failed."));
    assert!(out.contains(&format!("  {missing}  failed: No manifest found")));
    assert!(out.contains(&format!("  {ID2}  {} (700 B)", dir.join("b.tar").display())));
    // The shared connection is closed at the end of the batch.
    assert!(fake.state.lock().unwrap().disconnected);
}

#[tokio::test]
async fn out_with_more_than_one_id_is_refused_up_front() {
    let fake = FakeTelegram::new();
    let (dir, deps, _) = workspace(&fake, &[]);
    let err = run_restores_in(
        &[ID.into(), ID2.into()],
        &options(Some(&dir.join("x"))),
        &dir,
        &deps,
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string()
            .starts_with("--out names one file, and this run restores 2 backups.")
    );
    assert!(fake.calls().is_empty());

    let err = run_restores_in(&[ID.into(), ID.into()], &options(None), &dir, &deps)
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        format!(
            "{ID} is named twice. Restoring one backup twice would write the same file over itself — name it once."
        )
    );
}

#[tokio::test]
async fn a_batch_with_no_login_is_refused_once() {
    let fake = FakeTelegram::new();
    let (dir, deps, _) = workspace(&fake, &[]);
    std::fs::remove_file(deps.config_dir.join("config.json")).unwrap();
    let err = run_restores_in(&[ID.into(), ID2.into()], &options(None), &dir, &deps)
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "Not logged in — run \"telstore login\" first."
    );
    assert!(fake.calls().is_empty());
}

// --- encrypted -----------------------------------------------------------------------------

fn encrypted<'a>(id: &'a str, name: &'a str, content: Vec<u8>) -> Spec<'a> {
    Spec {
        id,
        name,
        content,
        chunk_size: 400,
        password: Some("correct horse"),
        hint: Some("the cat"),
    }
}

#[tokio::test]
async fn an_encrypted_backup_restores_to_its_plaintext_with_the_hint_shown() {
    let fake = FakeTelegram::new();
    let backup = post(&fake, &encrypted(ID, "s.tar", content(1000, 10)), |_| {});
    let (dir, mut deps, captured) = workspace(&fake, &["correct horse"]);
    deps.interactive = true;
    let out = dir.join("out.tar");

    run_restore(ID, &options(Some(&out)), &dir, &deps)
        .await
        .unwrap();

    assert_eq!(std::fs::read(&out).unwrap(), backup.content);
    let text = captured.out();
    assert!(text.contains("Hint   the cat"));
    assert!(text.contains("Lock   encrypted"));
}

#[tokio::test]
async fn three_wrong_passwords_stop_before_any_chunk_or_file() {
    let fake = FakeTelegram::new();
    post(&fake, &encrypted(ID, "s.tar", content(1000, 11)), |_| {});
    let (dir, mut deps, _) = workspace(&fake, &["wrong", "wrong", "wrong"]);
    deps.interactive = true;
    let out = dir.join("out.tar");

    let err = run_restore(ID, &options(Some(&out)), &dir, &deps)
        .await
        .unwrap_err();

    assert!(
        err.to_string()
            .contains("either the password is wrong or the manifest was altered")
    );
    assert_eq!(downloads(&fake), 0);
    assert!(!dir.join("out.tar.partial").exists());
}

#[tokio::test]
async fn an_encrypted_backup_with_no_terminal_is_refused_by_name() {
    let fake = FakeTelegram::new();
    post(&fake, &encrypted(ID, "s.tar", content(1000, 12)), |_| {});
    let (dir, deps, _) = workspace(&fake, &[]);
    let err = run_restore(ID, &options(Some(&dir.join("o"))), &dir, &deps)
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .starts_with(&format!("{ID} is encrypted, and there is no terminal here"))
    );
}

#[tokio::test]
async fn a_resumed_encrypted_restore_skips_decrypted_chunks() {
    let fake = FakeTelegram::new();
    let backup = post(&fake, &encrypted(ID, "s.tar", content(1000, 13)), |_| {});
    let (dir, mut deps, captured) = workspace(&fake, &["correct horse"]);
    deps.interactive = true;
    let out = dir.join("out.tar");
    // The .partial holds plaintext: chunks 1 and 2 decrypted, chunk 3 not yet there.
    let mut partial = backup.content[..800].to_vec();
    partial.extend(vec![0u8; 200]);
    std::fs::write(dir.join("out.tar.partial"), &partial).unwrap();

    run_restore(ID, &options(Some(&out)), &dir, &deps)
        .await
        .unwrap();

    assert_eq!(std::fs::read(&out).unwrap(), backup.content);
    assert!(
        captured
            .out()
            .contains("Chunk 2/3 already restored, skipping.")
    );
    assert_eq!(downloads(&fake), 1);
}

#[tokio::test]
async fn a_batch_under_one_password_asks_for_it_once() {
    let fake = FakeTelegram::new();
    let a = post(&fake, &encrypted(ID, "a.tar", content(900, 14)), |_| {});
    let b = post(&fake, &encrypted(ID2, "b.tar", content(500, 15)), |_| {});
    // One answer only: a second question would get an empty password and fail.
    let (dir, mut deps, _) = workspace(&fake, &["correct horse"]);
    deps.interactive = true;

    let batch = run_restores_in(&[ID.into(), ID2.into()], &options(None), &dir, &deps)
        .await
        .unwrap();

    assert_eq!(batch.failed, 0);
    assert_eq!(std::fs::read(dir.join("a.tar")).unwrap(), a.content);
    assert_eq!(std::fs::read(dir.join("b.tar")).unwrap(), b.content);
}

#[tokio::test]
async fn an_altered_encrypted_chunk_is_caught_by_its_ciphertext_sha256() {
    let fake = FakeTelegram::new();
    let spec = encrypted(ID, "s.tar", content(1000, 16));
    let prepared = prepare(&spec);
    let mut first = prepared.chunks[0].clone();
    first[3] ^= 1;
    let ids = vec![
        fake.post(CHAT, None, "", Some(first)),
        fake.post(CHAT, None, "", Some(prepared.chunks[1].clone())),
        fake.post(CHAT, None, "", Some(prepared.chunks[2].clone())),
    ];
    post_manifest(&fake, ID, &finish(&spec, &prepared, &ids).manifest);
    let (dir, mut deps, _) = workspace(&fake, &["correct horse"]);
    deps.interactive = true;

    let err = run_restore(ID, &options(Some(&dir.join("o"))), &dir, &deps)
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .starts_with("Chunk 1 has a sha256 that does not match the manifest.")
    );
}

// --- restore into a command ------------------------------------------------------------------

fn sh(script: &str) -> Vec<String> {
    vec!["sh".into(), "-c".into(), script.into()]
}

#[tokio::test]
async fn every_byte_reaches_the_command_in_order() {
    let fake = FakeTelegram::new();
    let backup = post(
        &fake,
        &Spec::plain(ID, content(250_000, 17), 100_000),
        |_| {},
    );
    let (dir, deps, captured) = workspace(&fake, &[]);
    let file = dir.join("piped");

    run_restore_stream(
        ID,
        &sh(&format!("cat > '{}'", file.display())),
        &options(None),
        false,
        &deps,
    )
    .await
    .unwrap();

    assert_eq!(std::fs::read(&file).unwrap(), backup.content);
    let out = captured.out();
    assert!(out.contains("Name   photos.tar (3 chunks, 244.1 KB)"));
    assert!(out.contains(&format!("Into   sh -c cat > '{}'", file.display())));
    assert!(out.contains("Done. telstore wrote 244.1 KB into sh, which exited 0."));
    // No temporary chunk file left behind.
    let tmp = telstore::state::temp_dir_for(&deps.config_dir);
    assert_eq!(std::fs::read_dir(tmp).unwrap().count(), 0);
}

#[tokio::test]
async fn a_chunk_with_the_wrong_sha256_never_reaches_the_command() {
    let fake = FakeTelegram::new();
    post(&fake, &Spec::plain(ID, content(2500, 18), 1000), |m| {
        m["chunks"][0]["sha256"] = json!("1".repeat(64))
    });
    let (dir, deps, _) = workspace(&fake, &[]);
    let file = dir.join("piped");

    let err = run_restore_stream(
        ID,
        &sh(&format!("cat > '{}'", file.display())),
        &options(None),
        false,
        &deps,
    )
    .await
    .unwrap_err();

    assert_eq!(
        err.to_string(),
        "Chunk 1 has a sha256 that does not match the manifest. sh was given nothing."
    );
    assert_eq!(std::fs::read(&file).unwrap_or_default().len(), 0);
}

#[tokio::test]
async fn a_later_bad_chunk_says_what_the_command_already_has() {
    let fake = FakeTelegram::new();
    post(&fake, &Spec::plain(ID, content(2500, 19), 1000), |m| {
        m["chunks"][2]["msgId"] = json!(4242)
    });
    let (dir, deps, _) = workspace(&fake, &[]);

    let err = run_restore_stream(ID, &sh("cat > /dev/null"), &options(None), false, &deps)
        .await
        .unwrap_err();
    let _ = dir;

    assert_eq!(
        err.to_string(),
        "Missing chunk 3/3: message 4242 is no longer in me. This backup cannot be restored. sh had already been \
         given 2.0 KB, which was correct but is not the whole backup — whatever it did with that is incomplete."
    );
}

#[tokio::test]
async fn a_command_that_exits_non_zero_after_reading_everything_fails() {
    let fake = FakeTelegram::new();
    post(&fake, &Spec::plain(ID, content(1500, 20), 1000), |_| {});
    let (_dir, deps, _) = workspace(&fake, &[]);

    let err = run_restore_stream(
        ID,
        &sh("cat > /dev/null; exit 3"),
        &options(None),
        false,
        &deps,
    )
    .await
    .unwrap_err();

    assert_eq!(
        err.to_string(),
        "sh exited 3 after receiving all 1.5 KB. telstore is not reporting a restore on its behalf: every byte was \
         correct and the command still did not finish."
    );
}

#[tokio::test]
async fn a_command_that_stops_reading_early_fails_even_with_exit_0() {
    let fake = FakeTelegram::new();
    post(
        &fake,
        &Spec::plain(ID, content(600_000, 21), 300_000),
        |_| {},
    );
    let (_dir, deps, _) = workspace(&fake, &[]);

    let err = run_restore_stream(
        ID,
        &sh("head -c 10 > /dev/null"),
        &options(None),
        false,
        &deps,
    )
    .await
    .unwrap_err();

    let text = err.to_string();
    assert!(
        text.starts_with("sh exited 0 with ") || text.starts_with("sh stopped reading with "),
        "unexpected: {text}"
    );
    assert!(text.ends_with("of 585.9 KB written into it, so it did not receive the backup. Nothing in the chat changed."));
}

#[tokio::test]
async fn nothing_is_downloaded_if_the_command_cannot_start() {
    let fake = FakeTelegram::new();
    post(&fake, &Spec::plain(ID, content(1500, 22), 1000), |_| {});
    let (_dir, deps, _) = workspace(&fake, &[]);

    let err = run_restore_stream(
        ID,
        &["no-such-command-telstore".into()],
        &options(None),
        false,
        &deps,
    )
    .await
    .unwrap_err();

    assert_eq!(
        err.to_string(),
        "Cannot run no-such-command-telstore: no such command on this machine."
    );
    assert_eq!(downloads(&fake), 0);
}

#[tokio::test]
async fn tarx_refuses_a_name_that_does_not_claim_gzip_before_downloading() {
    let fake = FakeTelegram::new();
    post(&fake, &Spec::plain(ID, content(1500, 23), 1000), |_| {});
    let (_dir, deps, _) = workspace(&fake, &[]);

    let err = run_restore_stream(
        ID,
        &["tar".into(), "xzf".into(), "-".into()],
        &options(None),
        true,
        &deps,
    )
    .await
    .unwrap_err();

    assert!(err.to_string().starts_with(&format!(
        "{ID} is called photos.tar, which does not claim to be gzipped, and tarx always extracts with \"tar xzf -\". \
         Run \"telstore restore {ID} -- tar xf -\""
    )));
    assert_eq!(downloads(&fake), 0);
}

#[tokio::test]
async fn an_encrypted_backup_reaches_the_command_as_plaintext() {
    let fake = FakeTelegram::new();
    let backup = post(&fake, &encrypted(ID, "s.tar", content(1000, 24)), |_| {});
    let (dir, mut deps, _) = workspace(&fake, &["correct horse"]);
    deps.interactive = true;
    let file = dir.join("piped");

    run_restore_stream(
        ID,
        &sh(&format!("cat > '{}'", file.display())),
        &options(None),
        false,
        &deps,
    )
    .await
    .unwrap();

    assert_eq!(std::fs::read(&file).unwrap(), backup.content);
}

// --- join ----------------------------------------------------------------------------------

/// A backup as someone downloaded it by hand: the manifest and its part files in one folder.
fn downloaded(spec: &Spec) -> (PathBuf, PathBuf, Backup) {
    let dir = temp_dir("join");
    let backup = finish(spec, &prepare(spec), &[]);
    for (i, bytes) in backup.chunks.iter().enumerate() {
        std::fs::write(dir.join(chunk_file_name(spec.id, i as u64)), bytes).unwrap();
    }
    let manifest = dir.join(manifest_file_name(spec.id));
    std::fs::write(&manifest, serialize_manifest(&backup.manifest)).unwrap();
    (dir, manifest, backup)
}

fn join_deps(answers: &[&str]) -> (Deps, Captured) {
    let config_dir = temp_dir("join-config");
    test_deps(
        config_dir,
        FakeTelegram::new().client(),
        answers.iter().map(|a| a.to_string()).collect(),
    )
}

#[tokio::test]
async fn join_reassembles_the_chunks_byte_for_byte() {
    let (dir, manifest, backup) = downloaded(&Spec::plain(ID, content(2500, 25), 1000));
    let (deps, captured) = join_deps(&[]);
    let out = dir.join("restored.tar");

    run_join_in(
        &manifest.to_string_lossy(),
        &options(Some(&out)),
        &dir,
        &deps,
    )
    .await
    .unwrap();

    assert_eq!(std::fs::read(&out).unwrap(), backup.content);
    assert!(!dir.join("restored.tar.joining").exists());
    assert!(
        captured
            .out()
            .contains(&format!("From   {}\n", dir.display()))
    );
}

#[tokio::test]
async fn join_without_out_uses_the_manifest_name_in_the_working_directory() {
    let (dir, manifest, backup) = downloaded(&Spec::plain(ID, content(900, 26), 1000));
    let cwd = temp_dir("join-cwd");
    let (deps, _) = join_deps(&[]);

    run_join_in(&manifest.to_string_lossy(), &options(None), &cwd, &deps)
        .await
        .unwrap();

    assert_eq!(
        std::fs::read(cwd.join("photos.tar")).unwrap(),
        backup.content
    );
    let _ = dir;
}

#[tokio::test]
async fn join_names_every_missing_chunk_at_once_and_writes_nothing() {
    let (dir, manifest, _) = downloaded(&Spec::plain(ID, content(3500, 27), 1000));
    std::fs::remove_file(dir.join(chunk_file_name(ID, 1))).unwrap();
    std::fs::remove_file(dir.join(chunk_file_name(ID, 3))).unwrap();
    std::fs::write(dir.join(chunk_file_name(ID, 2)), b"short").unwrap();
    let (deps, _) = join_deps(&[]);
    let out = dir.join("restored.tar");

    let err = run_join_in(
        &manifest.to_string_lossy(),
        &options(Some(&out)),
        &dir,
        &deps,
    )
    .await
    .unwrap_err();

    assert_eq!(
        err.to_string(),
        format!(
            "Cannot join {ID}:\n2 of 4 chunks are not in {}:\n  {ID}.part0002\n  {ID}.part0004\n{ID}.part0003 has 5 \
             bytes, the manifest records 1000 bytes.\nDownload them from the chat into that folder under exactly \
             these names and run join again. A browser that saved a name twice may have added \" (1)\" to it.",
            dir.display()
        )
    );
    assert!(!out.exists());
    assert!(!dir.join("restored.tar.joining").exists());
}

#[tokio::test]
async fn join_refuses_a_chunk_whose_bytes_do_not_match_and_leaves_no_file() {
    let (dir, manifest, _) = downloaded(&Spec::plain(ID, content(2500, 28), 1000));
    let mut bytes = std::fs::read(dir.join(chunk_file_name(ID, 1))).unwrap();
    bytes[0] ^= 1;
    std::fs::write(dir.join(chunk_file_name(ID, 1)), bytes).unwrap();
    let (deps, _) = join_deps(&[]);
    let out = dir.join("restored.tar");

    let err = run_join_in(
        &manifest.to_string_lossy(),
        &options(Some(&out)),
        &dir,
        &deps,
    )
    .await
    .unwrap_err();

    assert_eq!(
        err.to_string(),
        format!(
            "{ID}.part0002 does not match the sha256 the manifest records for chunk 2/3. It is damaged or belongs to \
             another backup — download it again."
        )
    );
    assert!(!out.exists());
    assert!(!dir.join("restored.tar.joining").exists());
}

#[tokio::test]
async fn join_refuses_an_id_that_is_not_a_plain_name() {
    let (dir, manifest, mut backup) = downloaded(&Spec::plain(ID, content(900, 29), 1000));
    backup.manifest["id"] = json!("../elsewhere");
    std::fs::write(&manifest, serialize_manifest(&backup.manifest)).unwrap();
    let (deps, _) = join_deps(&[]);

    let err = run_join_in(
        &manifest.to_string_lossy(),
        &options(Some(&dir.join("o"))),
        &dir,
        &deps,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().starts_with(
        "The manifest gives \"../elsewhere\" as its backup id, which is not a plain name"
    ));
}

#[tokio::test]
async fn join_says_which_manifest_path_does_not_exist() {
    let dir = temp_dir("join-missing");
    let missing = dir.join("nope.manifest.json");
    let (deps, _) = join_deps(&[]);

    let err = run_join_in(&missing.to_string_lossy(), &options(None), &dir, &deps)
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        format!(
            "Cannot read the manifest {0}: ENOENT: no such file or directory, open '{0}'",
            missing.display()
        )
    );
}

#[tokio::test]
async fn join_leaves_a_restore_partial_for_the_same_target_alone() {
    let (dir, manifest, backup) = downloaded(&Spec::plain(ID, content(1500, 30), 1000));
    let (deps, _) = join_deps(&[]);
    let out = dir.join("restored.tar");
    std::fs::write(dir.join("restored.tar.partial"), b"hours of downloading").unwrap();

    run_join_in(
        &manifest.to_string_lossy(),
        &options(Some(&out)),
        &dir,
        &deps,
    )
    .await
    .unwrap();

    assert_eq!(std::fs::read(&out).unwrap(), backup.content);
    assert_eq!(
        std::fs::read(dir.join("restored.tar.partial")).unwrap(),
        b"hours of downloading"
    );
}

#[tokio::test]
async fn an_encrypted_join_writes_plaintext_and_a_wrong_password_writes_nothing() {
    let (dir, manifest, backup) = downloaded(&encrypted(ID, "s.tar", content(1000, 31)));
    let out = dir.join("restored.tar");

    let (mut deps, _) = join_deps(&["no", "nope", "never"]);
    deps.interactive = true;
    let err = run_join_in(
        &manifest.to_string_lossy(),
        &options(Some(&out)),
        &dir,
        &deps,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("either the password is wrong"));
    assert!(!out.exists());

    let (mut deps, _) = join_deps(&["correct horse"]);
    deps.interactive = true;
    run_join_in(
        &manifest.to_string_lossy(),
        &options(Some(&out)),
        &dir,
        &deps,
    )
    .await
    .unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), backup.content);
}
