//! `telstore delete`, driven through FakeTelegram: what goes, in what order, and what is never
//! touched.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::anyhow;
use serde_json::{Value, json};
use telstore::caption::{Card, manifest_caption};
use telstore::cli::Options;
use telstore::commands::delete::{Knobs, MAX_DELETE_DOCUMENTS, run_deletes, run_deletes_with};
use telstore::commands::{Batch, test_deps};
use telstore::fake::FakeTelegram;
use telstore::manifest::{
    ChunkEntry, NewManifest, build_manifest, chunk_file_name, manifest_file_name,
    serialize_manifest,
};
use telstore::progress::system_clock;

const ID: &str = "telstore-20260905-7f3a91";
const CHAT: &str = "@store";

static N: AtomicUsize = AtomicUsize::new(0);

fn workspace() -> PathBuf {
    let n = N.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("telstore-delete-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let config = json!({"session": "s", "apiId": 1, "apiHash": "h", "settings": {"chat": CHAT}});
    telstore::config::save_config(config.as_object().unwrap(), &dir).unwrap();
    dir
}

/// Posts a finished backup: its chunks, then its manifest. Returns (chunk ids, manifest id).
fn post_backup(fake: &FakeTelegram, id: &str, chunks: usize) -> (Vec<i32>, i32) {
    post_backup_named(fake, id, id, chunks)
}

/// A backup whose manifest body claims `body_id` while its file name says `id`.
fn post_backup_named(
    fake: &FakeTelegram,
    id: &str,
    body_id: &str,
    chunks: usize,
) -> (Vec<i32>, i32) {
    let ids: Vec<i32> = (0..chunks)
        .map(|i| {
            fake.post(
                CHAT,
                Some(&chunk_file_name(id, i as u64)),
                "",
                Some(vec![7u8; 4]),
            )
        })
        .collect();
    let manifest = build_manifest(NewManifest {
        id: body_id,
        name: "data.tar",
        size: 4 * chunks as u64,
        chunk_size: 4,
        created_at: "2026-09-05T10:00:00.000Z".into(),
        note: None,
        enc: None,
        chunks: ids
            .iter()
            .enumerate()
            .map(|(i, msg)| ChunkEntry {
                i: i as u64,
                msg_id: Value::from(*msg),
                size: 4,
                sha256: "a".repeat(64),
                iv: None,
            })
            .collect(),
    });
    let caption = manifest_caption(&Card {
        id,
        name: "data.tar",
        size: 4 * chunks as u64,
        chunks: chunks as u64,
        created_at: "2026-09-05T10:00:00.000Z",
        note: None,
        encrypted: false,
        hint: None,
    });
    let manifest_id = fake.post(
        CHAT,
        Some(&manifest_file_name(id)),
        &caption,
        Some(serialize_manifest(&manifest)),
    );
    (ids, manifest_id)
}

fn ids_in(fake: &FakeTelegram) -> Vec<i32> {
    fake.messages_in(CHAT).iter().map(|m| m.id).collect()
}

fn yes() -> Options {
    Options {
        yes: true,
        ..Default::default()
    }
}

fn one(id: &str) -> Vec<String> {
    vec![id.to_string()]
}

#[tokio::test]
async fn removes_exactly_the_backups_messages_and_nothing_else() {
    let fake = FakeTelegram::new();
    let unrelated = fake.post(CHAT, Some("holiday.zip"), "", Some(vec![1]));
    // An id that starts with ours must not have its chunks taken for ours.
    let (other_chunks, other_manifest) = post_backup(&fake, "telstore-20260905-7f3a910", 2);
    let (_, _) = post_backup(&fake, ID, 3);
    let elsewhere = fake.post("@other", Some(&chunk_file_name(ID, 0)), "", Some(vec![1]));

    let dir = workspace();
    let (deps, out) = test_deps(dir.clone(), fake.client(), vec![]);
    let batch = run_deletes(&one(ID), &yes(), &deps).await.unwrap();

    assert_eq!(batch, Batch { failed: 0 });
    let mut expected = vec![unrelated];
    expected.extend(other_chunks);
    expected.push(other_manifest);
    assert_eq!(ids_in(&fake), expected);
    assert_eq!(fake.messages_in("@other")[0].id, elsewhere);

    let text = out.out();
    assert!(
        text.contains("Backup telstore-20260905-7f3a91\nFile   data.tar (12 B, 3 chunks)\nFrom   "),
        "{text}"
    );
    assert!(text.contains(
        "\nDone. Removed telstore-20260905-7f3a91 from @store: 3 chunk messages and its manifest.\n"
    ));
    assert!(!text.contains("found by reading"));
}

#[tokio::test]
async fn chunks_go_before_the_manifest() {
    let fake = FakeTelegram::new();
    let (chunks, manifest) = post_backup(&fake, ID, 3);
    // Every chunk deletion fails (twice: the test deps retry once).
    fake.fail("delete_messages", anyhow!("500: SERVER_SAID_NO"));
    fake.fail("delete_messages", anyhow!("500: SERVER_SAID_NO"));

    let (deps, _) = test_deps(workspace(), fake.client(), vec![]);
    let err = run_deletes(&one(ID), &yes(), &deps)
        .await
        .unwrap_err()
        .to_string();

    assert!(err.starts_with("Removed 0 of 3 chunk messages of telstore-20260905-7f3a91, then Telegram refused: 500: SERVER_SAID_NO. The manifest was left in place on purpose"), "{err}");
    assert!(err.ends_with("Run the same command again to finish."));
    let mut all = chunks.clone();
    all.push(manifest);
    assert_eq!(
        ids_in(&fake),
        all,
        "nothing may go when the chunks could not"
    );

    // And running it again finishes the job.
    let (deps, _) = test_deps(workspace(), fake.client(), vec![]);
    run_deletes(&one(ID), &yes(), &deps).await.unwrap();
    assert!(ids_in(&fake).is_empty());
}

#[tokio::test]
async fn a_second_run_finishes_a_delete_interrupted_after_the_chunks() {
    let fake = FakeTelegram::new();
    let (chunks, manifest) = post_backup(&fake, ID, 3);
    // A first run removed the chunks and died before the manifest.
    fake.state
        .lock()
        .unwrap()
        .chats
        .get_mut(CHAT)
        .unwrap()
        .retain(|m| !chunks.contains(&m.id));

    let (deps, out) = test_deps(workspace(), fake.client(), vec![]);
    run_deletes(&one(ID), &yes(), &deps).await.unwrap();

    assert!(ids_in(&fake).is_empty());
    assert!(out.out().contains(
        "Done. Removed telstore-20260905-7f3a91 from @store: 3 chunk messages and its manifest."
    ));
    let deletes: Vec<String> = fake
        .calls()
        .into_iter()
        .filter(|c| c.starts_with("delete_messages"))
        .collect();
    assert_eq!(deletes.len(), 2);
    let _ = manifest;
}

#[tokio::test]
async fn refuses_without_confirmation() {
    let fake = FakeTelegram::new();
    post_backup(&fake, ID, 2);
    let before = ids_in(&fake);

    for answer in ["n", ""] {
        let (deps, _) = test_deps(workspace(), fake.client(), vec![answer.to_string()]);
        let err = run_deletes(&one(ID), &Options::default(), &deps)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "Cancelled on request.");
    }
    assert_eq!(ids_in(&fake), before);
    assert!(
        !fake
            .calls()
            .iter()
            .any(|c| c.starts_with("delete_messages"))
    );

    let (deps, _) = test_deps(workspace(), fake.client(), vec!["y".into()]);
    run_deletes(&one(ID), &Options::default(), &deps)
        .await
        .unwrap();
    assert!(ids_in(&fake).is_empty());
}

#[tokio::test]
async fn a_manifest_describing_another_backup_is_refused() {
    let fake = FakeTelegram::new();
    post_backup_named(&fake, ID, "telstore-20260101-aaaaaa", 2);
    let before = ids_in(&fake);

    let (deps, _) = test_deps(workspace(), fake.client(), vec![]);
    let err = run_deletes(&one(ID), &yes(), &deps)
        .await
        .unwrap_err()
        .to_string();

    assert_eq!(
        err,
        "The manifest named telstore-20260905-7f3a91.manifest.json describes backup \"telstore-20260101-aaaaaa\", \
         not telstore-20260905-7f3a91. Its message ids point at another backup's chunks, so telstore is not deleting \
         anything."
    );
    assert_eq!(ids_in(&fake), before);
}

#[tokio::test]
async fn an_unknown_id_is_refused() {
    let fake = FakeTelegram::new();
    fake.post(CHAT, Some("holiday.zip"), "", Some(vec![1]));
    let (deps, _) = test_deps(workspace(), fake.client(), vec![]);
    let err = run_deletes(&one(ID), &yes(), &deps)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.starts_with(
            "No backup telstore-20260905-7f3a91 found in @store, and no unfinished record"
        ),
        "{err}"
    );
    assert_eq!(fake.messages_in(CHAT).len(), 1);
}

fn save_record(dir: &std::path::Path, done: Value, extra: Value) {
    let mut record = json!({"v": 1, "kind": "stream", "id": ID, "chat": CHAT, "name": "a.tar", "chunkSize": 4, "done": done});
    for (k, v) in extra.as_object().unwrap() {
        record[k] = v.clone();
    }
    telstore::state::save_state("streamkey", record.as_object().unwrap(), dir).unwrap();
}

#[tokio::test]
async fn an_unfinished_backup_goes_with_its_record_and_the_chunks_nothing_named() {
    let fake = FakeTelegram::new();
    let a = fake.post(CHAT, Some(&chunk_file_name(ID, 0)), "", Some(vec![1]));
    let b = fake.post(CHAT, Some(&chunk_file_name(ID, 1)), "", Some(vec![1]));
    // A chunk the record never named: a second Ctrl-C's leftover.
    let stray = fake.post(CHAT, Some(&chunk_file_name(ID, 2)), "", Some(vec![1]));
    let keep = fake.post(CHAT, Some("later.zip"), "", Some(vec![1]));

    let dir = workspace();
    save_record(
        &dir,
        json!({"0": {"msgId": a, "size": 1, "sha256": "x"}, "1": {"msgId": b, "size": 1, "sha256": "x"}}),
        json!({}),
    );

    let (deps, out) = test_deps(dir.clone(), fake.client(), vec!["y".into()]);
    run_deletes(&one(ID), &Options::default(), &deps)
        .await
        .unwrap();

    assert_eq!(ids_in(&fake), vec![keep]);
    assert!(telstore::state::find_states(ID, &dir).unwrap().is_empty());
    let text = out.out();
    assert!(
        text.contains(
            "Backup telstore-20260905-7f3a91 (unfinished — no manifest in the chat)\nFile   a.tar\n"
        ),
        "{text}"
    );
    assert!(text.contains("Also   1 chunk message of this backup that no manifest and no record on this machine names, found by reading @store"));
    assert!(text.contains("Done. Removed 3 chunk messages from @store and dropped the local record of telstore-20260905-7f3a91."));
    assert!(text.contains("That includes 1 chunk message of this backup"));
    let _ = stray;
}

#[tokio::test]
async fn a_record_with_a_message_id_that_is_not_one_is_refused_whole() {
    let fake = FakeTelegram::new();
    let a = fake.post(CHAT, Some(&chunk_file_name(ID, 0)), "", Some(vec![1]));
    let dir = workspace();
    save_record(
        &dir,
        json!({"0": {"msgId": a, "size": 1, "sha256": "x"}, "1": {"msgId": "12", "size": 1, "sha256": "x"}}),
        json!({}),
    );

    let (deps, _) = test_deps(dir.clone(), fake.client(), vec![]);
    let err = run_deletes(&one(ID), &yes(), &deps)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("gives \"12\" as the message id of chunk 2, which is not a message id."),
        "{err}"
    );
    assert_eq!(ids_in(&fake), vec![a]);
    assert_eq!(telstore::state::find_states(ID, &dir).unwrap().len(), 1);
}

#[tokio::test]
async fn a_manifest_only_the_record_names_is_removed_last() {
    let fake = FakeTelegram::new();
    let a = fake.post(CHAT, Some(&chunk_file_name(ID, 0)), "", Some(vec![1]));
    // A card the search cannot see (no file name a search would match), named by the record.
    let card = fake.post(CHAT, Some("renamed"), "", Some(vec![1]));
    let dir = workspace();
    save_record(
        &dir,
        json!({"0": {"msgId": a, "size": 1, "sha256": "x"}}),
        json!({"manifestMsgId": card}),
    );

    let (deps, out) = test_deps(dir, fake.client(), vec![]);
    run_deletes(&one(ID), &yes(), &deps).await.unwrap();

    assert!(ids_in(&fake).is_empty());
    let text = out.out();
    assert!(
        text.contains("(unfinished — its record names a manifest the chat search did not return)"),
        "{text}"
    );
    assert!(text.contains(
        "Removed telstore-20260905-7f3a91 from @store: 1 chunk message and its manifest."
    ));
}

#[tokio::test]
async fn a_walk_stopped_by_its_ceiling_does_not_say_done() {
    let fake = FakeTelegram::new();
    let a = fake.post(CHAT, Some(&chunk_file_name(ID, 0)), "", Some(vec![1]));
    for n in 0..3 {
        fake.post(CHAT, Some(&format!("filler-{n}.zip")), "", Some(vec![1]));
    }
    let late = fake.post(CHAT, Some(&chunk_file_name(ID, 4)), "", Some(vec![1]));
    let dir = workspace();
    save_record(
        &dir,
        json!({"0": {"msgId": a, "size": 1, "sha256": "x"}}),
        json!({}),
    );

    let (deps, out) = test_deps(dir, fake.client(), vec![]);
    let knobs = Knobs {
        max_documents: 3,
        progress: None,
        now: system_clock(),
    };
    run_deletes_with(&one(ID), &yes(), &deps, &knobs)
        .await
        .unwrap();

    assert_eq!(ids_in(&fake).len(), 3, "only the fillers are left");
    assert!(!ids_in(&fake).contains(&late));
    let text = out.out();
    assert!(!text.contains("Done."), "{text}");
    assert!(text.contains(
        "telstore read the newest 3 documents of @store without reaching the start of this backup"
    ));
    assert_eq!(MAX_DELETE_DOCUMENTS, 20_000);
}

#[tokio::test]
async fn a_batch_deletes_every_id_after_one_question() {
    let fake = FakeTelegram::new();
    let keep = fake.post(CHAT, Some("holiday.zip"), "", Some(vec![1]));
    post_backup(&fake, "telstore-20260901-000001", 2);
    post_backup(&fake, "telstore-20260902-000002", 2);
    let ids = vec![
        "telstore-20260901-000001".to_string(),
        "telstore-20260902-000002".to_string(),
    ];

    // No terminal and no --yes: nothing goes.
    let (deps, _) = test_deps(workspace(), fake.client(), vec![]);
    let err = run_deletes(&ids, &Options::default(), &deps)
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(
        err,
        "2 backups to delete, and no terminal to confirm that in. Run again with --yes to delete them without being asked."
    );
    assert_eq!(ids_in(&fake).len(), 7);

    let (mut deps, out) = test_deps(workspace(), fake.client(), vec!["y".into()]);
    deps.interactive = true;
    let batch = run_deletes(&ids, &Options::default(), &deps).await.unwrap();
    assert_eq!(batch, Batch { failed: 0 });
    assert_eq!(ids_in(&fake), vec![keep]);
    let text = out.out();
    assert!(text.starts_with("Deleting 2 backups from https://web.telegram.org/k/#@store\n\n  telstore-20260901-000001  data.tar  8 B  2 chunks\n"), "{text}");
    assert!(text.contains("[1/2] telstore-20260901-000001"));
    assert!(text.contains("2 backups: 2 deleted, 0 failed.\n\n  telstore-20260901-000001  2 chunk messages removed with its manifest\n"));
}

#[tokio::test]
async fn a_batch_with_an_unknown_id_deletes_nothing() {
    let fake = FakeTelegram::new();
    post_backup(&fake, "telstore-20260901-000001", 2);
    let before = ids_in(&fake);
    let ids = vec![
        "telstore-20260901-000001".to_string(),
        "telstore-20260909-ffffff".to_string(),
    ];

    let (deps, _) = test_deps(workspace(), fake.client(), vec![]);
    let err = run_deletes(&ids, &yes(), &deps)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.starts_with(
            "Nothing was deleted: telstore-20260909-ffffff — no manifest for it in @store"
        ),
        "{err}"
    );
    assert_eq!(ids_in(&fake), before);

    let twice = vec![
        "telstore-20260901-000001".to_string(),
        "telstore-20260901-000001".to_string(),
    ];
    let err = run_deletes(&twice, &yes(), &deps)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.starts_with("telstore-20260901-000001 is named twice."));
}

#[tokio::test]
async fn a_batch_counts_the_ids_telegram_refused() {
    let fake = FakeTelegram::new();
    let (first, _) = post_backup(&fake, "telstore-20260901-000001", 1);
    post_backup(&fake, "telstore-20260902-000002", 1);
    let ids = vec![
        "telstore-20260901-000001".to_string(),
        "telstore-20260902-000002".to_string(),
    ];
    fake.fail("delete_messages", anyhow!("500: NO"));
    fake.fail("delete_messages", anyhow!("500: NO"));

    let (deps, out) = test_deps(workspace(), fake.client(), vec![]);
    let batch = run_deletes(&ids, &yes(), &deps).await.unwrap();
    assert_eq!(batch, Batch { failed: 1 });
    assert!(ids_in(&fake).contains(&first[0]));
    assert_eq!(
        ids_in(&fake).len(),
        2,
        "the first backup is untouched, the second gone"
    );
    assert!(out.out().contains("2 backups: 1 deleted, 1 failed."));
    assert!(
        out.err()
            .contains("telstore-20260901-000001 failed: Removed 0 of 1 chunk message")
    );
}
