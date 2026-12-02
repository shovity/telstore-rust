//! The file upload and the stream upload, driven end to end against the fake Telegram.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::Result;
use async_trait::async_trait;
use serde_json::{Value, json};

use telstore::cipher::{ChunkCipher, open_manifest};
use telstore::cli::Options;
use telstore::commands::upload::{UploadContext, run_upload, run_uploads};
use telstore::commands::upload_stream::{StreamOptions, run_stream_upload_with};
use telstore::commands::{Captured, Deps, Interrupted, test_deps};
use telstore::config::save_config;
use telstore::fake::{FakeMessage, FakeTelegram};
use telstore::manifest::parse_manifest;
use telstore::password::NewPassword;
use telstore::state::{find_states, list_states, temp_dir_for};
use telstore::tg::{Client, Doc, InputFile, Me, PartStream, Telegram};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn workspace(settings: Value) -> PathBuf {
    let n = NEXT.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("telstore-upload-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let config = json!({ "session": "s", "apiId": 1, "apiHash": "h", "settings": settings });
    save_config(config.as_object().unwrap(), &dir.join("config")).unwrap();
    dir
}

fn write_file(dir: &Path, name: &str, bytes: &[u8]) -> String {
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();
    path.to_string_lossy().into_owned()
}

fn bytes_of(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

fn deps_for(dir: &Path, client: Client) -> (Deps, Captured) {
    let (mut deps, captured) = test_deps(dir.join("config"), client, Vec::new());
    deps.part_size = 128;
    (deps, captured)
}

fn with_password(mut deps: Deps, password: &str) -> Deps {
    let password = password.to_string();
    let again = password.clone();
    deps.ask_new_password = Arc::new(move || {
        Ok(NewPassword {
            password: password.clone(),
            hint: Some("pet".into()),
        })
    });
    deps.read_secret = Arc::new(move |_| Ok(again.clone()));
    deps
}

fn options(chunk_size: Option<&str>) -> Options {
    Options {
        chunk_size: chunk_size.map(String::from),
        upload_concurrency: Some("2".into()),
        ..Default::default()
    }
}

fn chunks(messages: &[FakeMessage]) -> Vec<FakeMessage> {
    messages
        .iter()
        .filter(|m| {
            !m.file_name
                .as_deref()
                .unwrap_or("")
                .ends_with(".manifest.json")
        })
        .cloned()
        .collect()
}

fn manifests(messages: &[FakeMessage]) -> Vec<FakeMessage> {
    messages
        .iter()
        .filter(|m| {
            m.file_name
                .as_deref()
                .unwrap_or("")
                .ends_with(".manifest.json")
        })
        .cloned()
        .collect()
}

/// The fake, with the nth `send_document` (counting from 1) failing.
struct FailSendAt {
    inner: FakeTelegram,
    at: Vec<usize>,
    sends: AtomicUsize,
}

#[async_trait]
impl Telegram for FailSendAt {
    async fn save_part(
        &self,
        file_id: i64,
        part: i32,
        total: i32,
        big: bool,
        bytes: Vec<u8>,
    ) -> Result<()> {
        self.inner.save_part(file_id, part, total, big, bytes).await
    }
    async fn send_document(
        &self,
        chat: &str,
        file: &InputFile,
        file_name: &str,
        caption: &str,
    ) -> Result<i32> {
        let n = self.sends.fetch_add(1, Ordering::SeqCst) + 1;
        if self.at.contains(&n) {
            anyhow::bail!("connection dropped mid-transfer");
        }
        self.inner
            .send_document(chat, file, file_name, caption)
            .await
    }
    async fn documents(
        &self,
        chat: &str,
        search: Option<&str>,
        limit: i32,
        offset_id: i32,
    ) -> Result<Vec<Doc>> {
        self.inner.documents(chat, search, limit, offset_id).await
    }
    async fn messages(&self, chat: &str, ids: &[i32]) -> Result<Vec<Doc>> {
        self.inner.messages(chat, ids).await
    }
    async fn delete_messages(&self, chat: &str, ids: &[i32]) -> Result<()> {
        self.inner.delete_messages(chat, ids).await
    }
    async fn download(&self, doc: &Doc, offset: u64) -> Result<Box<dyn PartStream>> {
        self.inner.download(doc, offset).await
    }
    async fn me(&self) -> Result<Me> {
        self.inner.me().await
    }
    async fn disconnect(&self) {
        self.inner.disconnect().await
    }
}

fn failing(fake: &FakeTelegram, at: &[usize]) -> Client {
    Arc::new(FailSendAt {
        inner: fake.clone(),
        at: at.to_vec(),
        sends: AtomicUsize::new(0),
    })
}

fn single() -> UploadContext<'static> {
    UploadContext {
        files_after_note: false,
        secret: None,
        shared: None,
    }
}

// --- file upload ---

#[tokio::test]
async fn chunks_go_up_first_and_the_manifest_last() {
    let dir = workspace(json!({ "chat": "@store" }));
    let content = bytes_of(1, 1000);
    let file = write_file(&dir, "data.tar", &content);
    let fake = FakeTelegram::new();
    let (deps, captured) = deps_for(&dir, fake.client());

    let done = run_upload(&file, &options(Some("400")), &deps, single())
        .await
        .unwrap();
    assert_eq!(done.chunks, 3);

    let messages = fake.messages_in("@store");
    assert_eq!(messages.len(), 4);
    assert!(
        messages[3]
            .file_name
            .as_deref()
            .unwrap()
            .ends_with(".manifest.json")
    );
    let joined: Vec<u8> = chunks(&messages)
        .iter()
        .flat_map(|m| m.bytes.as_ref().unwrap().to_vec())
        .collect();
    assert_eq!(joined, content);
    assert_eq!(messages[0].caption, format!("📦 {} · 1/3", done.id));

    let manifest = parse_manifest(messages[3].bytes.as_ref().unwrap()).unwrap();
    assert_eq!(manifest.size, 1000);
    assert_eq!(manifest.chunks.len(), 3);
    assert_eq!(manifest.raw["chunks"][1]["msgId"], json!(messages[1].id));
    assert!(messages[3].caption.contains("#telstore"));

    assert!(list_states(&dir.join("config")).unwrap().is_empty());
    assert!(captured.out().contains(&format!(
        "Done. Restore with:\n  telstore restore {}",
        done.id
    )));
}

#[tokio::test]
async fn a_rerun_after_a_failure_skips_finished_chunks_and_keeps_the_id() {
    let dir = workspace(json!({ "chat": "@store" }));
    let content = bytes_of(2, 1000);
    let file = write_file(&dir, "data.tar", &content);
    let fake = FakeTelegram::new();

    let (deps, _) = deps_for(&dir, failing(&fake, &[2]));
    let err = run_upload(&file, &options(Some("400")), &deps, single())
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "connection dropped mid-transfer");

    // The record names the one chunk in the chat.
    let states = list_states(&dir.join("config")).unwrap();
    assert_eq!(states.len(), 1);
    let id = states[0].record["id"].as_str().unwrap().to_string();
    assert_eq!(states[0].record["done"].as_object().unwrap().len(), 1);
    assert!(manifests(&fake.messages_in("@store")).is_empty());

    let (deps, captured) = deps_for(&dir, fake.client());
    let done = run_upload(&file, &options(None), &deps, single())
        .await
        .unwrap();
    assert_eq!(done.id, id);
    assert!(
        captured
            .out()
            .contains("Chunk 1/3 already uploaded, skipping.")
    );

    let messages = fake.messages_in("@store");
    assert_eq!(chunks(&messages).len(), 3);
    let joined: Vec<u8> = chunks(&messages)
        .iter()
        .flat_map(|m| m.bytes.as_ref().unwrap().to_vec())
        .collect();
    assert_eq!(joined, content);
    assert_eq!(manifests(&messages).len(), 1);
    assert!(list_states(&dir.join("config")).unwrap().is_empty());
}

#[tokio::test]
async fn a_different_chunk_size_flag_is_refused_but_a_configured_one_yields() {
    let dir = workspace(json!({ "chat": "@store", "chunkSize": "500" }));
    let file = write_file(&dir, "data.tar", &bytes_of(3, 1000));
    let fake = FakeTelegram::new();

    let (deps, _) = deps_for(&dir, failing(&fake, &[2]));
    run_upload(&file, &options(Some("400")), &deps, single())
        .await
        .unwrap_err();

    let (deps, _) = deps_for(&dir, fake.client());
    let err = run_upload(&file, &options(Some("300")), &deps, single())
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.starts_with(
            "This unfinished backup is cut into 400 B chunks, but --chunk-size asks for 300 B"
        ),
        "{err}"
    );
    assert!(err.contains("cannot be re-cut"));
    assert_eq!(chunks(&fake.messages_in("@store")).len(), 1);

    // The configured 500 is a preference, not a disagreement: the backup keeps its 400.
    let done = run_upload(&file, &options(None), &deps, single())
        .await
        .unwrap();
    assert_eq!(done.chunks, 3);
    let manifest = parse_manifest(
        manifests(&fake.messages_in("@store"))[0]
            .bytes
            .as_ref()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(manifest.chunk_size, 400);
}

#[tokio::test]
async fn a_resume_to_another_chat_is_refused() {
    let dir = workspace(json!({ "chat": "@store" }));
    let file = write_file(&dir, "data.tar", &bytes_of(4, 1000));
    let fake = FakeTelegram::new();
    let (deps, _) = deps_for(&dir, failing(&fake, &[2]));
    run_upload(&file, &options(Some("400")), &deps, single())
        .await
        .unwrap_err();

    let (deps, _) = deps_for(&dir, fake.client());
    let mut other = options(None);
    other.chat = Some("@elsewhere".into());
    let err = run_upload(&file, &other, &deps, single())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.starts_with(
        "This unfinished backup is going to @store, but the current command targets @elsewhere"
    ));
}

#[tokio::test]
async fn an_encrypted_upload_round_trips_through_the_sealed_manifest() {
    let dir = workspace(json!({ "chat": "@store" }));
    let content = bytes_of(5, 700);
    let file = write_file(&dir, "secret.tar", &content);
    let fake = FakeTelegram::new();
    let (deps, captured) = deps_for(&dir, fake.client());
    let deps = with_password(deps, "correct horse");

    let mut opts = options(Some("400"));
    opts.encrypt = true;
    run_upload(&file, &opts, &deps, single()).await.unwrap();
    assert!(captured.out().contains("Lock   encrypted (hint: pet)"));

    let messages = fake.messages_in("@store");
    let manifest = parse_manifest(manifests(&messages)[0].bytes.as_ref().unwrap()).unwrap();
    assert!(manifest.is_encrypted());
    assert!(open_manifest(&manifest, "wrong").unwrap().is_none());
    let opened = open_manifest(&manifest, "correct horse").unwrap().unwrap();

    let mut plain = Vec::new();
    for (i, message) in chunks(&messages).iter().enumerate() {
        let mut bytes = message.bytes.as_ref().unwrap().to_vec();
        assert_ne!(bytes[..], content[i * 400..(i * 400 + bytes.len())]);
        let iv = manifest.raw["chunks"][i]["iv"].as_str().unwrap();
        ChunkCipher::new(&opened.keys.chunk_key, iv)
            .unwrap()
            .apply(&mut bytes, 0);
        use sha2::Digest;
        assert_eq!(
            hex::encode(sha2::Sha256::digest(&bytes)),
            opened.plain_sha256[i]
        );
        plain.extend(bytes);
    }
    assert_eq!(plain, content);
}

#[tokio::test]
async fn an_encrypted_resume_refuses_another_password_and_a_plain_run() {
    let dir = workspace(json!({ "chat": "@store" }));
    let file = write_file(&dir, "secret.tar", &bytes_of(6, 1000));
    let fake = FakeTelegram::new();
    let mut opts = options(Some("400"));
    opts.encrypt = true;

    let (deps, _) = deps_for(&dir, failing(&fake, &[2]));
    run_upload(&file, &opts, &with_password(deps, "first"), single())
        .await
        .unwrap_err();

    let (deps, _) = deps_for(&dir, fake.client());
    let err = run_upload(
        &file,
        &opts,
        &with_password(deps.clone(), "second"),
        single(),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        err.starts_with("That is not the password backup telstore-"),
        "{err}"
    );

    let err = run_upload(&file, &options(None), &deps, single())
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.starts_with("This unfinished backup is encrypted, and this run has no --encrypt."),
        "{err}"
    );

    let done = run_upload(&file, &opts, &with_password(deps, "first"), single())
        .await
        .unwrap();
    let manifest = parse_manifest(
        manifests(&fake.messages_in("@store"))[0]
            .bytes
            .as_ref()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(manifest.id(), done.id);
    assert!(open_manifest(&manifest, "first").unwrap().is_some());
}

#[tokio::test]
async fn a_missing_file_with_a_one_word_note_names_the_quoting_mistake() {
    let dir = workspace(json!({ "chat": "@store" }));
    let fake = FakeTelegram::new();
    let (deps, _) = deps_for(&dir, fake.client());
    let mut opts = options(None);
    opts.note = Some("quarterly".into());
    let missing = dir.join("accounts").to_string_lossy().into_owned();
    let ctx = UploadContext {
        files_after_note: true,
        secret: None,
        shared: None,
    };
    let err = run_upload(&missing, &opts, &deps, ctx)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.starts_with(&format!(
        "File does not exist: {missing}. This run also carries --note \"quarterly\""
    )));
}

// --- batch ---

#[tokio::test]
async fn a_batch_counts_its_failures_and_carries_on() {
    let dir = workspace(json!({ "chat": "@store" }));
    let files: Vec<String> = (0..3)
        .map(|i| write_file(&dir, &format!("f{i}.tar"), &bytes_of(i, 300)))
        .collect();
    let fake = FakeTelegram::new();
    let (deps, captured) = deps_for(&dir, failing(&fake, &[3]));
    let mut opts = options(None);
    opts.yes = true;

    let batch = run_uploads(&files, &opts, false, &deps).await.unwrap();
    assert_eq!(batch.failed, 1);

    let out = captured.out();
    assert!(out.contains("3 files: 2 uploaded, 1 failed."), "{out}");
    assert!(out.contains("  f1.tar  failed: connection dropped mid-transfer"));
    assert!(out.contains("Restore with: telstore restore <backup-id>"));
    assert!(
        captured
            .err()
            .contains("\nf1.tar failed: connection dropped mid-transfer\n")
    );
    assert_eq!(manifests(&fake.messages_in("@store")).len(), 2);
    // One connection, closed once by the batch.
    assert!(fake.state.lock().unwrap().disconnected);
}

#[tokio::test]
async fn a_batch_without_a_terminal_asks_for_yes_and_sends_nothing() {
    let dir = workspace(json!({ "chat": "@store" }));
    let files: Vec<String> = (0..2)
        .map(|i| write_file(&dir, &format!("f{i}.tar"), &bytes_of(i, 10)))
        .collect();
    let fake = FakeTelegram::new();
    let (deps, _) = deps_for(&dir, fake.client());
    let err = run_uploads(&files, &options(None), false, &deps)
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(
        err,
        "2 files to upload, and no terminal to confirm that in. Run again with --yes to upload them without being asked."
    );
    assert!(fake.calls().is_empty());

    let (mut deps, captured) = test_deps(dir.join("config"), fake.client(), vec!["n".into()]);
    deps.interactive = true;
    let err = run_uploads(&files, &options(None), false, &deps)
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(err, "Cancelled on request.");
    assert!(
        captured.out().starts_with(
            "2 files, 20 B, to https://web.telegram.org/k/#@store\n\n  f0.tar  10 B\n"
        )
    );
    assert!(fake.calls().is_empty());
}

#[tokio::test]
async fn a_file_named_twice_is_refused_before_anything_is_sent() {
    let dir = workspace(json!({ "chat": "@store" }));
    let file = write_file(&dir, "a.tar", b"abc");
    let fake = FakeTelegram::new();
    let (deps, _) = deps_for(&dir, fake.client());
    let mut opts = options(None);
    opts.yes = true;
    let err = run_uploads(&[file.clone(), file.clone()], &opts, false, &deps)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.starts_with(&format!("{file} is named twice")));
    assert!(fake.calls().is_empty());
}

// --- stream upload ---

fn sh(script: &str) -> Vec<String> {
    vec!["sh".into(), "-c".into(), script.into()]
}

fn stream_hooks() -> StreamOptions {
    StreamOptions {
        on_abortable: Arc::new(|_, _| {}),
        ..Default::default()
    }
}

#[tokio::test]
async fn a_stream_that_exits_zero_becomes_a_backup_with_the_manifest_last() {
    let dir = workspace(json!({ "chat": "@store" }));
    let fake = FakeTelegram::new();
    let (deps, captured) = deps_for(&dir, fake.client());
    let mut opts = options(Some("10"));
    opts.note = Some("nightly".into());

    let done = run_stream_upload_with(
        "a.tar",
        &sh("printf 0123456789abcdefghijklmnopqrstuvwxy"),
        &opts,
        &deps,
        &stream_hooks(),
    )
    .await
    .unwrap();
    assert_eq!((done.chunks, done.size), (4, 35));

    let messages = fake.messages_in("@store");
    assert_eq!(messages.len(), 5);
    assert!(
        messages[4]
            .file_name
            .as_deref()
            .unwrap()
            .ends_with(".manifest.json")
    );
    assert_eq!(messages[0].caption, format!("📦 {} · 1", done.id));
    let joined: Vec<u8> = chunks(&messages)
        .iter()
        .flat_map(|m| m.bytes.as_ref().unwrap().to_vec())
        .collect();
    assert_eq!(joined, b"0123456789abcdefghijklmnopqrstuvwxy");
    let manifest = parse_manifest(messages[4].bytes.as_ref().unwrap()).unwrap();
    assert_eq!(manifest.raw["note"], "nightly");
    assert_eq!(manifest.raw["name"], "a.tar");

    assert!(
        find_states(&done.id, &dir.join("config"))
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        std::fs::read_dir(temp_dir_for(&dir.join("config")))
            .unwrap()
            .count(),
        0
    );
    assert!(
        captured
            .out()
            .contains("From   sh -c printf 0123456789abcdefghijklmnopqrstuvwxy\n")
    );
}

#[tokio::test]
async fn a_producer_that_exits_non_zero_leaves_nothing_in_the_chat() {
    let dir = workspace(json!({ "chat": "@store" }));
    let fake = FakeTelegram::new();
    let (deps, captured) = deps_for(&dir, fake.client());

    let err = run_stream_upload_with(
        "a.tar",
        &sh("printf 0123456789abcdefghij; exit 3"),
        &options(Some("10")),
        &deps,
        &stream_hooks(),
    )
    .await
    .unwrap_err()
    .to_string();
    assert_eq!(
        err,
        "sh exited 3 after writing 20 B. telstore is not sending the manifest: what it wrote is an unfinished file."
    );
    assert!(fake.messages_in("@store").is_empty());
    assert!(fake.calls().iter().any(|c| c == "delete_messages @store"));
    assert!(
        captured
            .err()
            .contains("Removing the 2 messages this run already sent...")
    );
    assert!(list_states(&dir.join("config")).unwrap().is_empty());
}

#[tokio::test]
async fn a_rollback_that_fails_keeps_the_record_and_names_the_delete_command() {
    let dir = workspace(json!({ "chat": "@store" }));
    let fake = FakeTelegram::new();
    fake.fail("delete_messages", anyhow::anyhow!("500: INTERNAL"));
    fake.fail("delete_messages", anyhow::anyhow!("500: INTERNAL"));
    let (deps, _) = deps_for(&dir, fake.client());

    let err = run_stream_upload_with(
        "a.tar",
        &sh("printf 0123456789; exit 1"),
        &options(Some("10")),
        &deps,
        &stream_hooks(),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.starts_with("sh exited 1 after writing 10 B."), "{err}");
    assert!(err.contains("telstore then removed 0 of the 1 message it had sent before Telegram refused: 500: INTERNAL."));
    assert!(err.contains("Run \"telstore delete telstore-"));
    assert!(err.ends_with(" --chat @store\" to remove them."), "{err}");
    let states = list_states(&dir.join("config")).unwrap();
    assert_eq!(states.len(), 1);
    assert_eq!(states[0].record["kind"], "stream");
    assert_eq!(fake.messages_in("@store").len(), 1);
}

#[tokio::test]
async fn a_stream_that_writes_nothing_is_refused() {
    let dir = workspace(json!({ "chat": "@store" }));
    let fake = FakeTelegram::new();
    let (deps, _) = deps_for(&dir, fake.client());
    let err = run_stream_upload_with(
        "a.tar",
        &sh("true"),
        &options(Some("10")),
        &deps,
        &stream_hooks(),
    )
    .await
    .unwrap_err();
    assert_eq!(
        err.to_string(),
        "sh wrote nothing, so there is no backup to make."
    );
    assert!(list_states(&dir.join("config")).unwrap().is_empty());
}

#[tokio::test]
async fn more_chunks_than_the_limit_names_chunk_size() {
    let dir = workspace(json!({ "chat": "@store" }));
    let fake = FakeTelegram::new();
    let (deps, _) = deps_for(&dir, fake.client());
    let hooks = StreamOptions {
        max_chunks: 2,
        ..stream_hooks()
    };
    let exact = run_stream_upload_with(
        "a.tar",
        &sh("printf 01234567890123456789"),
        &options(Some("10")),
        &deps,
        &hooks,
    )
    .await;
    assert_eq!(exact.unwrap().chunks, 2);

    let err = run_stream_upload_with(
        "a.tar",
        &sh("printf 012345678901234567890"),
        &options(Some("10")),
        &deps,
        &hooks,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        err.starts_with("This command has already produced 2 chunks of 10 B and has not finished")
    );
}

#[tokio::test]
async fn the_abort_stops_the_run_and_takes_its_chunks_with_it() {
    let dir = workspace(json!({ "chat": "@store" }));
    let fake = FakeTelegram::new();
    let (deps, _) = deps_for(&dir, fake.client());

    let handed: Arc<std::sync::Mutex<Option<(telstore::interrupt::Abort, String)>>> =
        Default::default();
    let slot = handed.clone();
    let hooks = StreamOptions {
        on_abortable: Arc::new(move |abort, chat| *slot.lock().unwrap() = Some((abort, chat))),
        ..Default::default()
    };

    // Once the first chunk is in the chat, Ctrl-C arrives while the producer is still sleeping.
    let watcher = {
        let fake = fake.clone();
        let handed = handed.clone();
        tokio::spawn(async move {
            while fake.messages_in("@store").is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            let (abort, chat) = handed.lock().unwrap().clone().unwrap();
            assert_eq!(chat, "@store");
            abort();
        })
    };

    let started = std::time::Instant::now();
    let err = run_stream_upload_with(
        "a.tar",
        &sh("printf 0123456789ab; sleep 20; printf more"),
        &options(Some("10")),
        &deps,
        &hooks,
    )
    .await
    .unwrap_err();
    watcher.await.unwrap();

    assert!(err.downcast_ref::<Interrupted>().is_some(), "{err}");
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    assert!(fake.messages_in("@store").is_empty());
    assert!(list_states(&dir.join("config")).unwrap().is_empty());
}

#[tokio::test]
async fn an_encrypted_stream_sends_ciphertext_under_a_manifest_that_opens() {
    let dir = workspace(json!({ "chat": "@store" }));
    let fake = FakeTelegram::new();
    let (deps, _) = deps_for(&dir, fake.client());
    let deps = with_password(deps, "pw");
    let mut opts = options(Some("10"));
    opts.encrypt = true;

    run_stream_upload_with(
        "a.tar",
        &sh("printf 0123456789abcde"),
        &opts,
        &deps,
        &stream_hooks(),
    )
    .await
    .unwrap();
    let messages = fake.messages_in("@store");
    let manifest = parse_manifest(manifests(&messages)[0].bytes.as_ref().unwrap()).unwrap();
    let opened = open_manifest(&manifest, "pw").unwrap().unwrap();
    let mut plain = Vec::new();
    for (i, message) in chunks(&messages).iter().enumerate() {
        let mut bytes = message.bytes.as_ref().unwrap().to_vec();
        let iv = manifest.raw["chunks"][i]["iv"].as_str().unwrap();
        ChunkCipher::new(&opened.keys.chunk_key, iv)
            .unwrap()
            .apply(&mut bytes, 0);
        plain.extend(bytes);
    }
    assert_eq!(plain, b"0123456789abcde");
}
