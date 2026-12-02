//! `telstore list`: the backups in the destination, newest first, read off the manifest cards.
//! Walked rather than searched unless `--search` is given: Telegram's text index has answered
//! nothing about a chat full of backups, and "No backups found" is a sentence someone acts on.

use std::io::IsTerminal;

use anyhow::{Result, bail};

use crate::caption::{ParsedCard, parse_manifest_caption, terminal_safe};
use crate::cli::Options;
use crate::commands::Deps;
use crate::config::{config_file, display, load_config};
use crate::js::{is_js_space, iso_string, js_trim, len16, pad_end, pad_start, quote, slice16};
use crate::manifest::MANIFEST_SUFFIX;
use crate::progress::{Clock, WalkNotice, Writer, system_clock};
use crate::session::assert_logged_in;
use crate::settings::{require_chat, resolve_settings};
use crate::text::{chat_name, describe_chat};
use crate::tg::{Doc, PageOptions, close_quietly, walk_documents, walk_manifest_search};

const UNKNOWN: &str = "—";
const GAP: &str = "  ";

/// The note has no shape at all; 500 characters of it would push every column off the side.
const NOTE_WIDTH: usize = 40;

/// What list reads depends on how big the backups are, not how many: the chunks between two
/// manifests are one document each. 60 per backup covers about 105GB at the default chunk size.
pub const DOCUMENTS_PER_BACKUP: u64 = 60;

/// A search result is already a manifest; its budget only covers what the term check discards.
pub const RESULTS_PER_BACKUP: u64 = 20;

/// --limit takes any whole number, so the budget needs an end of its own.
pub const MAX_LIST_DOCUMENTS: u64 = 10_000;

pub fn document_budget(limit: u64, per_backup: u64) -> u64 {
    limit.saturating_mul(per_backup).min(MAX_LIST_DOCUMENTS)
}

const DEEPER_HINT: &str =
    "\"telstore list --search <text>\" reaches older ones without reading every chunk in between.";

/// Telegram matches whole words only, the one way a search comes back empty over a backup
/// that is plainly there.
const SEARCH_MISS_HELP: &str = "Telegram matches whole words: \"projex\" finds projex.zip, \"proj\" does not. Run \
                                \"telstore list\" without --search to see every backup without going through the \
                                search index.";

struct Column {
    header: &'static str,
    right: bool,
}

const COLUMNS: [Column; 7] = [
    Column {
        header: "BACKUP ID",
        right: false,
    },
    Column {
        header: "FILE",
        right: false,
    },
    Column {
        header: "SIZE",
        right: true,
    },
    Column {
        header: "CHUNKS",
        right: true,
    },
    Column {
        header: "CREATED",
        right: false,
    },
    Column {
        header: "NOTE",
        right: false,
    },
    Column {
        header: "LOCK",
        right: false,
    },
];
const NOTE: usize = 5;
const LOCK: usize = 6;

fn shorten(note: &str) -> String {
    if len16(note) > NOTE_WIDTH {
        format!("{}…", slice16(note, NOTE_WIDTH - 1))
    } else {
        note.to_string()
    }
}

fn backup_id_from_file_name(file_name: &str) -> String {
    file_name[..file_name.len() - MANIFEST_SUFFIX.len()].to_string()
}

fn utc_day(unix_seconds: i64) -> String {
    iso_string(unix_seconds.saturating_mul(1000))[..10].to_string()
}

fn file_name(doc: &Doc) -> &str {
    doc.file_name.as_deref().unwrap_or_default()
}

/// A non-empty string, as JavaScript's truthiness reads one.
fn present(text: &Option<String>) -> Option<&str> {
    text.as_deref().filter(|t| !t.is_empty())
}

/// The id always comes from the file name telstore wrote; the caption, which a person can
/// edit, only decorates. A card that cannot be read back leaves the rest unknown.
fn to_row(doc: &Doc) -> [String; 7] {
    let id = backup_id_from_file_name(file_name(doc));
    let Some(card) = parse_manifest_caption(&doc.caption) else {
        let u = || UNKNOWN.to_string();
        return [id, u(), u(), u(), utc_day(doc.date), u(), u()];
    };

    // The hint is where somebody who forgot a password looks first; it comes off an editable
    // caption, so it is made safe to print.
    let lock = if card.encrypted {
        match present(&card.hint) {
            Some(hint) => format!("🔒 {}", shorten(&terminal_safe(hint))),
            None => "🔒".into(),
        }
    } else {
        UNKNOWN.into()
    };

    [
        id,
        card.name.clone(),
        card.size.clone(),
        card.chunks.to_string(),
        slice16(&card.created_at, 10),
        present(&card.note)
            .map(shorten)
            .unwrap_or_else(|| UNKNOWN.into()),
        lock,
    ]
}

/// An empty term is not a question: answering it with every backup would look exactly like
/// a search that matched everything.
fn parse_search_term(raw: Option<&str>) -> Result<Option<String>> {
    let Some(raw) = raw else { return Ok(None) };
    let term = js_trim(raw);
    if term.is_empty() {
        bail!(
            "--search is empty. Write the word to look for, or leave the flag off — \"list\" without it shows every backup."
        );
    }
    Ok(Some(term.to_string()))
}

/// The fields a person remembers about a backup. The whole note, not the 40 characters shown.
fn searchable_fields(doc: &Doc, card: Option<&ParsedCard>) -> Vec<String> {
    let id = backup_id_from_file_name(file_name(doc));
    match card {
        None => vec![id, utc_day(doc.date)],
        Some(card) => vec![
            id,
            card.name.clone(),
            card.note.clone().unwrap_or_default(),
            slice16(&card.created_at, 10),
        ],
    }
}

/// Telegram decides what comes back; this decides what is true. The index answers a term the
/// way it wants to, so a hit is shown only if the term really is in one of the fields.
fn matches_term(doc: &Doc, term: &str) -> bool {
    let card = parse_manifest_caption(&doc.caption);
    searchable_fields(doc, card.as_ref())
        .iter()
        .any(|field| field.to_lowercase().contains(term))
}

fn render_table(rows: &[[String; 7]]) -> Vec<String> {
    // A column of dashes tells most people nothing they did not already know.
    let columns: Vec<usize> = (0..COLUMNS.len())
        .filter(|&k| {
            (k != NOTE || rows.iter().any(|row| row[NOTE] != UNKNOWN))
                && (k != LOCK || rows.iter().any(|row| row[LOCK] != UNKNOWN))
        })
        .collect();

    let widths: Vec<usize> = columns
        .iter()
        .map(|&k| {
            rows.iter()
                .map(|row| len16(&row[k]))
                .fold(len16(COLUMNS[k].header), usize::max)
        })
        .collect();

    let line = |cells: Vec<&str>| -> String {
        let joined = cells
            .iter()
            .enumerate()
            .map(|(i, cell)| {
                if COLUMNS[columns[i]].right {
                    pad_start(cell, widths[i])
                } else {
                    pad_end(cell, widths[i])
                }
            })
            .collect::<Vec<_>>()
            .join(GAP);
        joined.trim_end_matches(is_js_space).to_string()
    };

    let mut lines = vec![line(columns.iter().map(|&k| COLUMNS[k].header).collect())];
    for row in rows {
        lines.push(line(columns.iter().map(|&k| row[k].as_str()).collect()));
    }
    lines
}

pub async fn run_list(options: &Options, deps: &Deps) -> Result<()> {
    // Drawn on stderr and only onto a terminal: list is piped into grep, and a carriage return
    // in a log file is rubbish.
    let progress = if std::io::stderr().is_terminal() {
        Some(deps.write_err.clone())
    } else {
        None
    };
    run_list_with(options, deps, progress, system_clock()).await
}

/// `run_list` with the walk notice's writer and clock given, for tests.
pub async fn run_list_with(
    options: &Options,
    deps: &Deps,
    progress: Option<Writer>,
    now: Clock,
) -> Result<()> {
    let config = load_config(&deps.config_dir)?;
    let settings = resolve_settings(
        &options.overrides(),
        &config,
        &display(&config_file(&deps.config_dir)),
    )?;
    // Before the login gate: a bad term is the user's own typing.
    let term = parse_search_term(options.search.as_deref())?;
    // The login before the destination.
    assert_logged_in(&config)?;
    let chat = require_chat(&settings)?;
    let limit = settings.limit;

    let client = deps.connect(&config, settings.verbose).await?;

    // --search is the one place worth paying the index for: it narrows, matches_term decides.
    let unit = if term.is_some() {
        "search results"
    } else {
        "documents"
    };
    let budget = document_budget(
        limit,
        if term.is_some() {
            RESULTS_PER_BACKUP
        } else {
            DOCUMENTS_PER_BACKUP
        },
    );
    let wanted = term.as_ref().map(|t| t.to_lowercase());
    let name = chat_name(&chat);

    let mut found: Vec<Doc> = Vec::new();
    let mut read: u64 = 0;
    let mut notice = progress.map(|write| WalkNotice::new(write, now));

    let page = PageOptions {
        max: Some(budget as usize),
        retry: deps.retry.clone(),
        ..Default::default()
    };
    let each = |doc: Doc| -> Result<bool> {
        read += 1;
        if let Some(notice) = notice.as_mut() {
            notice.tick(&format!(
                "Reading {name}… {read} {unit}, {} backup{}",
                found.len(),
                if found.len() == 1 { "" } else { "s" }
            ));
        }

        if !file_name(&doc).ends_with(MANIFEST_SUFFIX) {
            return Ok(true);
        }
        if let Some(wanted) = &wanted
            && !matches_term(&doc, wanted)
        {
            return Ok(true);
        }

        found.push(doc);
        // Everything past here is older than the backups asked for.
        Ok((found.len() as u64) < limit)
    };

    let walked = match &term {
        Some(term) => walk_manifest_search(&*client, &chat, term, &page, each).await,
        None => walk_documents(&*client, &chat, &page, each).await,
    };
    if let Some(notice) = &notice {
        notice.clear();
    }
    close_quietly(&*client).await;
    walked?;

    // Anything said about the whole chat stops at the edge of what was read.
    let capped = (found.len() as u64) < limit && read >= budget;

    deps.log(&format!("Destination  {}", describe_chat(&chat)));
    if let Some(term) = &term {
        deps.log(&format!("Search       {}", quote(term)));
    }
    deps.log("");

    let rows: Vec<[String; 7]> = found.iter().map(to_row).collect();

    if rows.is_empty() {
        if let Some(term) = &term {
            deps.log(&if capped {
                format!(
                    "No backups matching {} in the newest {budget} {unit} from {name}. There may be older ones further \
                     back.",
                    quote(term)
                )
            } else {
                format!("No backups matching {} in {name}.", quote(term))
            });
            deps.log(SEARCH_MISS_HELP);
            return Ok(());
        }

        deps.log(&if capped {
            format!("No backups in the newest {budget} {unit} of {name}. There may be older ones further back. {DEEPER_HINT}")
        } else {
            format!("No backups found in {name}. Upload one with: telstore <file>")
        });
        return Ok(());
    }

    for line in render_table(&rows) {
        deps.log(&line);
    }

    deps.log("");
    deps.log(&format!(
        "{} backup{}{}. Restore with: telstore restore <backup-id>",
        rows.len(),
        if rows.len() == 1 { "" } else { "s" },
        term.as_ref()
            .map(|t| format!(" matching {}", quote(t)))
            .unwrap_or_default()
    ));

    if capped {
        deps.log(&format!(
            "Read the newest {budget} {unit} in {name} to find them — there may be older {} further back.{}",
            if term.is_some() { "matches" } else { "backups" },
            if term.is_some() { String::new() } else { format!(" {DEEPER_HINT}") }
        ));
    }

    Ok(())
}
