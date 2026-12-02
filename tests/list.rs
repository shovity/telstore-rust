//! `telstore list`, driven through FakeTelegram.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::json;
use telstore::caption::{Card, manifest_caption};
use telstore::cli::Options;
use telstore::commands::list::{
    DOCUMENTS_PER_BACKUP, MAX_LIST_DOCUMENTS, document_budget, run_list, run_list_with,
};
use telstore::commands::test_deps;
use telstore::fake::FakeTelegram;
use telstore::manifest::manifest_file_name;

const CHAT: &str = "@store";

static N: AtomicUsize = AtomicUsize::new(0);

fn workspace() -> PathBuf {
    let n = N.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("telstore-list-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let config = json!({"session": "s", "apiId": 1, "apiHash": "h", "settings": {"chat": CHAT}});
    telstore::config::save_config(config.as_object().unwrap(), &dir).unwrap();
    dir
}

struct Backup<'a> {
    id: &'a str,
    name: &'a str,
    size: u64,
    chunks: u64,
    created_at: &'a str,
    note: Option<&'a str>,
    hint: Option<&'a str>,
    encrypted: bool,
}

fn post(fake: &FakeTelegram, b: &Backup) -> i32 {
    let caption = manifest_caption(&Card {
        id: b.id,
        name: b.name,
        size: b.size,
        chunks: b.chunks,
        created_at: b.created_at,
        note: b.note,
        encrypted: b.encrypted,
        hint: b.hint,
    });
    fake.post(
        CHAT,
        Some(&manifest_file_name(b.id)),
        &caption,
        Some(b"{}".to_vec()),
    )
}

const DATA_TAR: Backup = Backup {
    id: "telstore-20260905-7f3a91",
    name: "data.tar",
    size: 22_998_546_842,
    chunks: 12,
    created_at: "2026-09-05T16:40:12.000Z",
    note: None,
    hint: None,
    encrypted: false,
};

const PHOTOS: Backup = Backup {
    id: "telstore-20260901-9de447",
    name: "photos.zip",
    size: 985_949_798,
    chunks: 1,
    created_at: "2026-09-01T08:02:00.000Z",
    note: None,
    hint: None,
    encrypted: false,
};

fn chunk(fake: &FakeTelegram, n: usize) {
    fake.post(
        CHAT,
        Some(&format!("telstore-20260905-7f3a91.part{n:04}")),
        "",
        Some(vec![1]),
    );
}

#[tokio::test]
async fn every_backup_gets_a_row_from_its_card() {
    let fake = FakeTelegram::new();
    post(&fake, &PHOTOS);
    chunk(&fake, 1);
    post(&fake, &DATA_TAR);
    let (deps, out) = test_deps(workspace(), fake.client(), vec![]);

    run_list(&Options::default(), &deps).await.unwrap();

    assert_eq!(
        out.out(),
        "Destination  https://web.telegram.org/k/#@store\n\
         \n\
         BACKUP ID                 FILE            SIZE  CHUNKS  CREATED\n\
         telstore-20260905-7f3a91  data.tar     21.4 GB      12  2026-09-05\n\
         telstore-20260901-9de447  photos.zip  940.3 MB       1  2026-09-01\n\
         \n\
         2 backups. Restore with: telstore restore <backup-id>\n"
    );
}

#[tokio::test]
async fn notes_locks_and_cards_that_cannot_be_read() {
    let fake = FakeTelegram::new();
    // A manifest with no card: what the message itself knows, and dashes.
    fake.post(
        CHAT,
        Some("telstore-20260820-aa11bb.manifest.json"),
        "#telstore old",
        Some(vec![1]),
    );
    let long = "x".repeat(60);
    post(
        &fake,
        &Backup {
            note: Some(&long),
            encrypted: true,
            hint: Some("the\x1b[2J cat"),
            ..DATA_TAR
        },
    );
    let (deps, out) = test_deps(workspace(), fake.client(), vec![]);

    run_list(&Options::default(), &deps).await.unwrap();

    let text = out.out();
    assert!(
        text.contains(&format!(" {}…  🔒 the[2J cat\n", "x".repeat(39))),
        "{text}"
    );
    assert!(!text.contains(&"x".repeat(40)));
    assert!(!text.contains('\x1b'));
    // The fake dates a message 2026-09-05 plus its id in seconds.
    assert!(text.contains("\ntelstore-20260820-aa11bb  —               —       —  2026-09-05  —                                         —\n"), "{text}");
    assert!(text.contains("NOTE"));
    assert!(text.contains("LOCK"));
}

#[tokio::test]
async fn an_empty_chat_says_so() {
    let fake = FakeTelegram::new();
    chunk(&fake, 1);
    let (deps, out) = test_deps(workspace(), fake.client(), vec![]);
    run_list(&Options::default(), &deps).await.unwrap();
    assert_eq!(
        out.out(),
        "Destination  https://web.telegram.org/k/#@store\n\nNo backups found in @store. Upload one with: telstore <file>\n"
    );
}

#[tokio::test]
async fn limit_caps_the_backups_and_the_walk_stops_there() {
    let fake = FakeTelegram::new();
    post(&fake, &PHOTOS);
    post(&fake, &DATA_TAR);
    let (deps, out) = test_deps(workspace(), fake.client(), vec![]);

    run_list(
        &Options {
            limit: Some("1".into()),
            ..Default::default()
        },
        &deps,
    )
    .await
    .unwrap();

    let text = out.out();
    assert!(text.contains("telstore-20260905-7f3a91"));
    assert!(!text.contains("telstore-20260901-9de447"));
    assert!(text.contains("\n1 backup. Restore with"));
    assert_eq!(
        fake.calls()
            .iter()
            .filter(|c| c.starts_with("documents"))
            .count(),
        1
    );
    assert_eq!(
        document_budget(1_000_000, DOCUMENTS_PER_BACKUP),
        MAX_LIST_DOCUMENTS
    );
}

#[tokio::test]
async fn a_walk_that_hits_its_ceiling_says_how_far_it_read() {
    let fake = FakeTelegram::new();
    post(&fake, &PHOTOS);
    for n in 0..70 {
        chunk(&fake, n);
    }
    let (deps, out) = test_deps(workspace(), fake.client(), vec![]);

    run_list(
        &Options {
            limit: Some("1".into()),
            ..Default::default()
        },
        &deps,
    )
    .await
    .unwrap();

    assert_eq!(
        out.out(),
        "Destination  https://web.telegram.org/k/#@store\n\nNo backups in the newest 60 documents of @store. There may be \
         older ones further back. \"telstore list --search <text>\" reaches older ones without reading every chunk in \
         between.\n"
    );
}

#[tokio::test]
async fn search_lists_only_the_backups_the_term_is_in() {
    let fake = FakeTelegram::new();
    post(&fake, &PHOTOS);
    post(&fake, &DATA_TAR);
    let (deps, out) = test_deps(workspace(), fake.client(), vec![]);

    run_list(
        &Options {
            search: Some(" PHOTOS ".into()),
            ..Default::default()
        },
        &deps,
    )
    .await
    .unwrap();

    let text = out.out();
    assert!(
        text.starts_with(
            "Destination  https://web.telegram.org/k/#@store\nSearch       \"PHOTOS\"\n\n"
        ),
        "{text}"
    );
    assert!(text.contains("telstore-20260901-9de447"));
    assert!(!text.contains("telstore-20260905-7f3a91"));
    assert!(
        text.contains("1 backup matching \"PHOTOS\". Restore with: telstore restore <backup-id>")
    );
    assert!(
        fake.calls()
            .iter()
            .all(|c| !c.starts_with("documents") || c == "documents @store")
    );
}

#[tokio::test]
async fn search_misses_and_empty_terms() {
    let fake = FakeTelegram::new();
    post(&fake, &PHOTOS);
    let (deps, out) = test_deps(workspace(), fake.client(), vec![]);

    run_list(
        &Options {
            search: Some("proj".into()),
            ..Default::default()
        },
        &deps,
    )
    .await
    .unwrap();
    assert!(
        out.out()
            .contains("No backups matching \"proj\" in @store.\nTelegram matches whole words:")
    );

    let err = run_list(
        &Options {
            search: Some("  ".into()),
            ..Default::default()
        },
        &deps,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().starts_with("--search is empty."));
}

#[tokio::test]
async fn a_short_walk_draws_nothing_and_a_long_one_draws_and_wipes() {
    let fake = FakeTelegram::new();
    for n in 0..300 {
        chunk(&fake, n);
    }
    let (deps, _) = test_deps(workspace(), fake.client(), vec![]);

    let drawn = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = drawn.clone();
    run_list_with(
        &Options::default(),
        &deps,
        Some(Arc::new(move |t: &str| sink.lock().unwrap().push(t.into()))),
        Arc::new(|| 1000),
    )
    .await
    .unwrap();
    assert!(drawn.lock().unwrap().is_empty());

    let clock = Arc::new(AtomicUsize::new(1000));
    let tick = clock.clone();
    let sink = drawn.clone();
    run_list_with(
        &Options::default(),
        &deps,
        Some(Arc::new(move |t: &str| sink.lock().unwrap().push(t.into()))),
        Arc::new(move || tick.fetch_add(10, Ordering::SeqCst) as u64),
    )
    .await
    .unwrap();
    let drawn = drawn.lock().unwrap();
    assert!(
        drawn
            .iter()
            .any(|t| t.contains("Reading @store… ") && t.contains(" documents, 0 backups"))
    );
    assert!(drawn.iter().all(|t| t.starts_with('\r')));
    let last = drawn.last().unwrap();
    assert!(last.starts_with('\r') && last.ends_with('\r') && last.trim().is_empty());
}
