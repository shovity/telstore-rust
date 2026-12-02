//! `telstore verify`, driven through FakeTelegram.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{Value, json};
use telstore::cli::Options;
use telstore::commands::verify::run_verifies;
use telstore::commands::{Batch, test_deps};
use telstore::fake::FakeTelegram;
use telstore::manifest::{
    ChunkEntry, NewManifest, build_manifest, chunk_file_name, manifest_file_name,
    serialize_manifest,
};

const ID: &str = "telstore-20260905-7f3a91";
const CHAT: &str = "@store";

static N: AtomicUsize = AtomicUsize::new(0);

fn workspace() -> PathBuf {
    let n = N.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("telstore-verify-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let config = json!({"session": "s", "apiId": 1, "apiHash": "h", "settings": {"chat": CHAT}});
    telstore::config::save_config(config.as_object().unwrap(), &dir).unwrap();
    dir
}

/// 1000 bytes in chunks of 400: 400, 400, 200. Returns the chunk message ids.
fn post_backup(fake: &FakeTelegram, id: &str, body_id: &str) -> Vec<i32> {
    let sizes = [400u64, 400, 200];
    let ids: Vec<i32> = sizes
        .iter()
        .enumerate()
        .map(|(i, size)| {
            fake.post(
                CHAT,
                Some(&chunk_file_name(id, i as u64)),
                "",
                Some(vec![0u8; *size as usize]),
            )
        })
        .collect();
    let manifest = build_manifest(NewManifest {
        id: body_id,
        name: "data.tar",
        size: 1000,
        chunk_size: 400,
        created_at: "2026-09-05T10:00:00.000Z".into(),
        note: None,
        enc: None,
        chunks: ids
            .iter()
            .zip(sizes)
            .enumerate()
            .map(|(i, (msg, size))| ChunkEntry {
                i: i as u64,
                msg_id: Value::from(*msg),
                size,
                sha256: "a".repeat(64),
                iv: None,
            })
            .collect(),
    });
    fake.post(
        CHAT,
        Some(&manifest_file_name(id)),
        "#telstore",
        Some(serialize_manifest(&manifest)),
    );
    ids
}

fn one() -> Vec<String> {
    vec![ID.to_string()]
}

#[tokio::test]
async fn a_backup_whose_chunks_are_all_there_verifies() {
    let fake = FakeTelegram::new();
    post_backup(&fake, ID, ID);
    let (deps, out) = test_deps(workspace(), fake.client(), vec![]);

    let batch = run_verifies(&one(), &Options::default(), &deps)
        .await
        .unwrap();

    assert_eq!(batch, Batch { failed: 0 });
    let text = out.out();
    assert!(
        text.starts_with(
            "Backup telstore-20260905-7f3a91\nFile   data.tar (1000 B, 3 chunks)\nIn     "
        ),
        "{text}"
    );
    assert!(text.contains("\n3 chunks present, at the sizes the manifest records.\nThis does not download them, so it cannot prove their contents.\n\nRestore with: telstore restore telstore-20260905-7f3a91\n"));
    // Only the manifest is downloaded, never a chunk.
    assert_eq!(
        fake.calls()
            .iter()
            .filter(|c| c.starts_with("download"))
            .count(),
        1
    );
}

#[tokio::test]
async fn a_missing_chunk_and_a_wrong_size_are_named_and_fail_the_run() {
    let fake = FakeTelegram::new();
    let ids = post_backup(&fake, ID, ID);
    {
        let mut state = fake.state.lock().unwrap();
        let chat = state.chats.get_mut(CHAT).unwrap();
        chat.retain(|m| m.id != ids[1]);
        let third = chat.iter_mut().find(|m| m.id == ids[2]).unwrap();
        third.bytes = Some(Arc::new(vec![0u8; 199]));
    }
    let (deps, out) = test_deps(workspace(), fake.client(), vec![]);

    let batch = run_verifies(&one(), &Options::default(), &deps)
        .await
        .unwrap();

    assert_eq!(batch, Batch { failed: 1 });
    let text = out.out();
    assert!(
        text.contains(&format!(
            "Chunk 2/3 is gone: message {} is no longer in @store.\n",
            ids[1]
        )),
        "{text}"
    );
    assert!(text.contains("Chunk 3/3 is 199 bytes in the chat, the manifest records 200.\n"));
    assert!(text.contains("\n3 chunks checked, 2 damaged. This backup cannot be restored.\n"));
    assert!(!text.contains("Restore with"));
}

#[tokio::test]
async fn a_chunk_carrying_another_file_name_is_named() {
    let fake = FakeTelegram::new();
    let ids = post_backup(&fake, ID, ID);
    {
        let mut state = fake.state.lock().unwrap();
        let first = state
            .chats
            .get_mut(CHAT)
            .unwrap()
            .iter_mut()
            .find(|m| m.id == ids[0])
            .unwrap();
        first.file_name = Some("holiday.zip".into());
    }
    let (deps, out) = test_deps(workspace(), fake.client(), vec![]);
    let batch = run_verifies(&one(), &Options::default(), &deps)
        .await
        .unwrap();
    assert_eq!(batch.failed, 1);
    assert!(out.out().contains(&format!(
        "Chunk 1/3 is message {}, which carries the file name \"holiday.zip\" rather than \"telstore-20260905-7f3a91.part0001\".",
        ids[0]
    )));
}

#[tokio::test]
async fn a_backup_with_no_manifest_is_refused_by_name() {
    let fake = FakeTelegram::new();
    let (deps, _) = test_deps(workspace(), fake.client(), vec![]);
    let err = run_verifies(&one(), &Options::default(), &deps)
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(
        err,
        "No backup telstore-20260905-7f3a91 found in @store. Check the id with \"telstore list\", or use --chat to \
         point at the right chat."
    );
}

#[tokio::test]
async fn a_manifest_naming_another_backup_is_refused() {
    let fake = FakeTelegram::new();
    post_backup(&fake, ID, "telstore-20260101-aaaaaa");
    let (deps, _) = test_deps(workspace(), fake.client(), vec![]);
    let err = run_verifies(&one(), &Options::default(), &deps)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.starts_with("The manifest named telstore-20260905-7f3a91.manifest.json describes backup \"telstore-20260101-aaaaaa\""), "{err}");
}

#[tokio::test]
async fn a_batch_checks_every_id_and_counts_the_failures() {
    let fake = FakeTelegram::new();
    post_backup(&fake, ID, ID);
    let ids = vec![ID.to_string(), "telstore-20260909-ffffff".to_string()];
    let (deps, out) = test_deps(workspace(), fake.client(), vec![]);

    let batch = run_verifies(&ids, &Options::default(), &deps)
        .await
        .unwrap();

    assert_eq!(batch, Batch { failed: 1 });
    let text = out.out();
    assert!(
        text.starts_with("[1/2] telstore-20260905-7f3a91\n"),
        "{text}"
    );
    assert!(text.contains("\n[2/2] telstore-20260909-ffffff\n"));
    assert!(text.ends_with(
        "2 backups: 1 verified, 1 failed.\n\n  telstore-20260905-7f3a91  3 chunks present\n  telstore-20260909-ffffff  failed: No \
         backup telstore-20260909-ffffff found in @store. Check the id with \"telstore list\", or use --chat to point \
         at the right chat.\n"
    ));
    assert!(
        out.err()
            .contains("telstore-20260909-ffffff failed: No backup")
    );

    let twice = vec![ID.to_string(), ID.to_string()];
    let err = run_verifies(&twice, &Options::default(), &deps)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.starts_with("telstore-20260905-7f3a91 is named twice."));
}
