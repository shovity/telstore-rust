//! `telstore delete <id>...`: removes a backup's chunk messages, then its manifest, then the
//! local records naming it. The one command that destroys data on Telegram on purpose, so
//! nothing goes that is not proven to belong to the backup, and nothing is reported gone that
//! may still be there (docs/design/delete.md).

use std::collections::BTreeSet;
use std::io::IsTerminal;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Result, bail};
use serde_json::Value;

use crate::cli::Options;
use crate::commands::{Batch, Deps};
use crate::config::{Config, config_file, display, load_config};
use crate::js::{js_trim, len16, number_string, pad_end, pad_start, safe_integer, stringify};
use crate::manifest::{
    backup_id_day, is_chunk_file_name, manifest_file_name, manifest_message_ids,
    parse_manifest_json,
};
use crate::progress::{
    Clock, WalkNotice, Writer, format_bytes, format_duration, plural, system_clock,
};
use crate::retry::RetryOptions;
use crate::session::assert_logged_in;
use crate::settings::{require_chat, resolve_settings};
use crate::state::{Found, clear_restore, clear_state, find_restores, find_states};
use crate::text::{chat_name, describe_chat};
use crate::tg::{
    Client, Doc, MESSAGE_BATCH_SIZE, PageOptions, Telegram, close_quietly, delete_messages,
    find_manifest_message, read_message_bytes, walk_documents,
};

/// What is printed when a card cannot be read back: a summary is not worth inventing.
const UNKNOWN: &str = "—";

/// How far back the walk reads before it stops without having proved it reached the start of
/// the backup: a whole backup at the chunk ceiling (10,001 documents) and then some.
pub const MAX_DELETE_DOCUMENTS: usize = 20_000;

/// The slack under the day the backup id carries. Subtracted: the floor has to sit below
/// everything the backup could have sent, whatever the uploading machine's clock said.
const DAY_SECONDS: i64 = 86_400;

/// The parts of a delete tests replace: the walk's ceiling, and where its notice is drawn.
#[derive(Clone)]
pub struct Knobs {
    pub max_documents: usize,
    /// Where the walk's notice goes; None draws nothing. Only a terminal gets one: delete is a
    /// command scripts run, and a carriage return in a log file is rubbish.
    pub progress: Option<Writer>,
    pub now: Clock,
}

impl Knobs {
    pub fn real(deps: &Deps) -> Self {
        Self {
            max_documents: MAX_DELETE_DOCUMENTS,
            progress: if std::io::stderr().is_terminal() {
                Some(deps.write_err.clone())
            } else {
                None
            },
            now: system_clock(),
        }
    }
}

/// What one delete did, for the batch summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Deleted {
    pub id: String,
    pub chunks: usize,
    pub manifest_deleted: bool,
    pub state_cleared: bool,
    /// Chunks only the walk of the chat found.
    pub strays: usize,
    /// Whether the walk got far enough back to say that was all of it.
    pub complete: bool,
}

/// JavaScript truthiness of a JSON value.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

fn describe_name(name: Option<&Value>) -> String {
    match name {
        Some(Value::String(s)) if !js_trim(s).is_empty() => s.clone(),
        _ => UNKNOWN.into(),
    }
}

fn describe_size(size: Option<&Value>) -> String {
    match safe_integer(size) {
        Some(n) if n >= 0 => format_bytes(n as f64),
        _ => UNKNOWN.into(),
    }
}

/// A stream record has no path, only the name the backup was given.
fn describe_record(state: Option<&serde_json::Map<String, Value>>) -> String {
    let named = state.and_then(|s| match s.get("name") {
        None | Some(Value::Null) => s.get("path"),
        other => other,
    });
    describe_name(named)
}

/// A message id names something about to be destroyed for good. Telegram's ids are 32-bit,
/// so a larger number names no message either.
fn message_id(n: i64) -> Option<i32> {
    i32::try_from(n).ok().filter(|id| *id >= 1)
}

/// The chunk ids an upload record lists, refused whole when any of them cannot be said
/// exactly. Sorted by chunk index so batches and errors are the same on every run.
fn state_message_ids(record: &Found) -> Result<Vec<i32>> {
    let id = record
        .record
        .get("id")
        .map(crate::js::value_string)
        .unwrap_or_else(|| "undefined".into());
    let file = display(&record.file);

    let entries: Vec<(String, Option<Value>)> = match record.record.get("done") {
        Some(Value::Object(map)) => map
            .iter()
            .map(|(k, v)| (k.clone(), Some(v.clone())))
            .collect(),
        Some(Value::Array(list)) => list
            .iter()
            .enumerate()
            .map(|(i, v)| (i.to_string(), Some(v.clone())))
            .collect(),
        _ => bail!(
            "The record of unfinished backup {id} does not list the chunks it sent. {file} is damaged — delete \
             that file by hand to drop the record, which leaves any chunks it did send sitting in the chat with \
             nothing to point at them."
        ),
    };

    let number = |key: &str| key.parse::<f64>().unwrap_or(f64::NAN);
    let mut entries = entries;
    entries.sort_by(|a, b| {
        number(&a.0)
            .partial_cmp(&number(&b.0))
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    entries
        .iter()
        .map(|(index, entry)| {
            let raw = entry.as_ref().and_then(|e| e.get("msgId"));
            match safe_integer(raw).and_then(message_id) {
                Some(msg_id) => Ok(msg_id),
                None => bail!(
                    "The record of unfinished backup {id} gives {} as the message id of chunk {}, which is not a \
                     message id. {file} is damaged, so telstore is not deleting anything.",
                    stringify(raw),
                    number_string(number(index) + 1.0)
                ),
            }
        })
        .collect()
}

/// The manifest a stream upload's failed rollback left in the chat, named by its record for
/// when Telegram's search index comes up empty. Kept apart from the chunk ids: the manifest
/// goes last, and counting it among them would make every count one too high.
fn state_manifest_id(record: &Found) -> Result<Option<i32>> {
    let raw = record.record.get("manifestMsgId");
    if matches!(raw, None | Some(Value::Null)) {
        return Ok(None);
    }
    match safe_integer(raw).and_then(message_id) {
        Some(id) => Ok(Some(id)),
        None => {
            let id = record
                .record
                .get("id")
                .map(crate::js::value_string)
                .unwrap_or_else(|| "undefined".into());
            bail!(
                "The record of unfinished backup {id} gives {} as the message id of its manifest, which is not a \
                 message id. {} is damaged, so telstore is not deleting anything.",
                stringify(raw),
                display(&record.file)
            )
        }
    }
}

struct Walk {
    chunks: Vec<i32>,
    manifest: Option<Doc>,
    read: usize,
    complete: bool,
}

/// Reads the chat newest first for every chunk carrying this backup's id, because neither the
/// manifest nor the record is a list of what is actually there. It stops only where every
/// floor agrees nothing of the backup lies further down: the oldest id the backup is known to
/// have sent (a record can be edited), and the day its id carries less a day (a clock can be
/// wrong). Chunks found never lower the floor: one deleted by hand would break the chain.
#[allow(clippy::too_many_arguments)]
async fn find_chunks_in_chat(
    client: &dyn Telegram,
    chat: &str,
    backup_id: &str,
    known: &BTreeSet<i32>,
    offset_id: i32,
    max: usize,
    retry: &RetryOptions,
    mut on_read: impl FnMut(usize, usize),
) -> Result<Walk> {
    let floor_id = known.iter().min().copied();
    let floor_date = backup_id_day(backup_id).map(|day| day - DAY_SECONDS);
    let manifest_name = manifest_file_name(backup_id);

    let mut chunks = Vec::new();
    let mut manifest: Option<Doc> = None;
    let mut read = 0usize;
    let mut reached_floor = false;

    let options = PageOptions {
        max: Some(max),
        retry: retry.clone(),
        offset_id,
        ..Default::default()
    };

    walk_documents(client, chat, &options, |doc| {
        read += 1;
        on_read(read, chunks.len());

        // Every chunk of this backup; which of them nothing names is decided once the card,
        // possibly further down, has been read.
        if is_chunk_file_name(backup_id, doc.file_name.as_deref()) {
            chunks.push(doc.id);
        } else if manifest.is_none() && doc.file_name.as_deref() == Some(manifest_name.as_str()) {
            // The rule find_manifest_message keeps, reached without the text index.
            manifest = Some(doc.clone());
        }

        let below_id = floor_id.map(|floor| doc.id <= floor);
        let below_date = floor_date.map(|floor| doc.date < floor);
        let floors: Vec<bool> = [below_id, below_date].into_iter().flatten().collect();

        if !floors.is_empty() && floors.iter().all(|b| *b) {
            reached_floor = true;
            return Ok(false);
        }
        Ok(true)
    })
    .await?;

    // A walk stopped by the budget alone is the only one that cannot say what is behind it.
    Ok(Walk {
        chunks,
        manifest,
        read,
        complete: reached_floor || read < max,
    })
}

fn stray_chunks(count: usize) -> String {
    format!(
        "{} of this backup that no manifest and no record on this machine names",
        plural(count as u64, "chunk message")
    )
}

/// What one delete knows before it connects. A local lookup that refuses should not cost a
/// connection first.
struct Prepared {
    config: Config,
    chat: String,
    verbose: bool,
    record: Option<Found>,
}

fn prepare(backup_id: &str, options: &Options, deps: &Deps) -> Result<Prepared> {
    let config = load_config(&deps.config_dir)?;
    let settings = resolve_settings(
        &options.overrides(),
        &config,
        &display(&config_file(&deps.config_dir)),
    )?;
    // Before require_chat: someone who never logged in should not be sent to pick a chat.
    assert_logged_in(&config)?;
    let chat = require_chat(&settings)?;

    let mut records = find_states(backup_id, &deps.config_dir)?;
    if records.len() > 1 {
        let files: Vec<String> = records.iter().map(|r| display(&r.file)).collect();
        bail!(
            "Two local records both claim to be backup {backup_id}: {}. telstore will not guess which one to drop — \
             remove the wrong one by hand and run again.",
            files.join(" and ")
        );
    }

    Ok(Prepared {
        config,
        chat,
        verbose: settings.verbose,
        record: records.pop(),
    })
}

fn retry_with_notice(deps: &Deps) -> RetryOptions {
    // A wait in the middle of destroying somebody's backup is always worth saying out loud,
    // so this announces from the first retry.
    let warn = deps.write_err.clone();
    deps.retry
        .with_on_retry(Arc::new(move |err, attempt, delay_ms, _| {
            warn(&format!(
                "\nTemporary error ({err}), retry {attempt} in {}.\n",
                format_duration(delay_ms as f64 / 1000.0)
            ))
        }))
}

/// Reads a manifest into the set of ids about to be destroyed, refusing one whose body names
/// another backup: its message ids would point at somebody else's chunks.
async fn read_manifest(
    client: &dyn Telegram,
    doc: &Doc,
    backup_id: &str,
    ids: &mut BTreeSet<i32>,
) -> Result<Value> {
    let parsed = parse_manifest_json(&read_message_bytes(client, doc).await?)?;

    if let Some(id) = parsed.get("id")
        && id.as_str() != Some(backup_id)
    {
        bail!(
            "The manifest named {} describes backup {}, not {backup_id}. Its message ids point at another backup's \
             chunks, so telstore is not deleting anything.",
            manifest_file_name(backup_id),
            stringify(Some(id))
        );
    }

    let listed = manifest_message_ids(&parsed)?;
    let mut checked = Vec::with_capacity(listed.len());
    for (index, raw) in listed.iter().enumerate() {
        match message_id(*raw) {
            Some(id) => checked.push(id),
            None => bail!(
                "Manifest gives {raw} as the message id of chunk {}, which is not a message id. Deleting from this \
                 manifest could remove the wrong messages, so telstore is not deleting anything.",
                index + 1
            ),
        }
    }
    ids.extend(checked);
    Ok(parsed)
}

async fn delete_on(
    client: &dyn Telegram,
    backup_id: &str,
    prepared: &Prepared,
    yes: bool,
    deps: &Deps,
    knobs: &Knobs,
) -> Result<Deleted> {
    let chat = prepared.chat.as_str();
    let record = prepared.record.as_ref();
    let retry = retry_with_notice(deps);

    let searched = find_manifest_message(client, chat, backup_id).await?;

    let mut manifest_message = searched.clone();
    let mut manifest: Option<Value> = None;
    let mut ids: BTreeSet<i32> = BTreeSet::new();

    if let Some(doc) = &manifest_message {
        manifest = Some(read_manifest(client, doc, backup_id, &mut ids).await?);
    }

    // An id in either source is a message this backup put in the chat; the record is a file a
    // hand edit can mangle, so its ids are taken too.
    if let Some(record) = record {
        ids.extend(state_message_ids(record)?);
    }

    // Then the chat's own answer. The walk starts under the card when the search found one:
    // the manifest is the last message a run sends, so nothing of it is newer.
    let mut notice = knobs
        .progress
        .clone()
        .map(|write| WalkNotice::new(write, knobs.now.clone()));
    let name = chat_name(chat);
    let walked = find_chunks_in_chat(
        client,
        chat,
        backup_id,
        &ids,
        searched.as_ref().map(|d| d.id).unwrap_or(0),
        knobs.max_documents,
        &deps.retry,
        |read, seen| {
            if let Some(notice) = notice.as_mut() {
                notice.tick(&format!(
                    "Reading {name}… {read} documents, {} of this backup",
                    plural(seen as u64, "chunk")
                ));
            }
        },
    )
    .await;
    if let Some(notice) = &notice {
        notice.clear();
    }
    let walk = walked?;

    if manifest_message.is_none()
        && let Some(doc) = walk.manifest.clone()
    {
        manifest = Some(read_manifest(client, &doc, backup_id, &mut ids).await?);
        manifest_message = Some(doc);
    }

    // Counted after the walk's own manifest has had its say, or a card the search missed would
    // have every chunk it names reported as a stray.
    let strays: Vec<i32> = walk
        .chunks
        .iter()
        .copied()
        .filter(|id| !ids.contains(id))
        .collect();
    ids.extend(strays.iter().copied());

    if manifest_message.is_none() && record.is_none() && ids.is_empty() {
        bail!(
            "No backup {backup_id} found in {name}{}, and no unfinished record of it on this machine. Check the id \
             with \"telstore list\", or use --chat to point at the right chat.",
            if walk.complete {
                String::new()
            } else {
                format!(" — the newest {} documents were read", walk.read)
            }
        );
    }

    // Ascending: the order the backup was sent in, and the order "removed 3 of 5" counts in.
    let chunk_ids: Vec<i32> = ids.iter().copied().collect();

    // The chat's own answer about the manifest wins over the record's.
    let manifest_id = match &manifest_message {
        Some(doc) => Some(doc.id),
        None => match record {
            Some(record) => state_manifest_id(record)?,
            None => None,
        },
    };

    // A manifest JSON that is not truthy describes nothing, as in the original.
    let card = manifest.as_ref().filter(|m| truthy(m));

    if let Some(card) = card {
        deps.log(&format!("Backup {backup_id}"));
        let count = card
            .get("chunks")
            .and_then(|c| c.as_array())
            .map(|c| c.len())
            .unwrap_or(0);
        deps.log(&format!(
            "File   {} ({}, {})",
            describe_name(card.get("name")),
            describe_size(card.get("size")),
            plural(count as u64, "chunk")
        ));
    } else {
        // "No manifest in the chat" is a claim, and the record can contradict it.
        deps.log(&format!(
            "Backup {backup_id} (unfinished — {}",
            if manifest_id.is_none() {
                "no manifest in the chat)"
            } else {
                "its record names a manifest the chat search did not return)"
            }
        ));
        deps.log(&format!(
            "File   {}",
            match record {
                Some(r) => describe_record(Some(&r.record)),
                None => UNKNOWN.into(),
            }
        ));
    }

    deps.log(&format!("From   {}", describe_chat(chat)));

    // Said before the question: the count in it already includes these.
    if !strays.is_empty() {
        deps.log(&format!(
            "Also   {}, found by reading {name}",
            stray_chunks(strays.len())
        ));
    }

    deps.log("");

    let prompt = if card.is_some() {
        format!("Delete this backup from {name}? The chunks cannot be recovered. [y/N] ")
    } else {
        format!(
            "Delete the {} it sent{}{}? The chunks cannot be recovered. [y/N] ",
            plural(chunk_ids.len() as u64, "chunk message"),
            if manifest_id.is_none() {
                ""
            } else {
                ", the manifest it named"
            },
            if record.is_some() {
                ", and its local record"
            } else {
                ""
            }
        )
    };

    if !yes && !(deps.confirm)(&prompt)? {
        bail!("Cancelled on request.");
    }

    let loud = chunk_ids.len() > MESSAGE_BATCH_SIZE;
    let removed = Arc::new(AtomicUsize::new(0));
    let on_batch = {
        let removed = removed.clone();
        let warn = deps.write_err.clone();
        move |done: usize, total: usize| {
            removed.store(done, Ordering::SeqCst);
            if loud {
                warn(&format!("\rRemoving chunk messages {done}/{total}…"));
            }
        }
    };

    if let Err(err) = delete_messages(
        client,
        chat,
        &chunk_ids,
        &retry,
        MESSAGE_BATCH_SIZE,
        Some(&on_batch),
    )
    .await
    {
        // What is still standing that can name the rest, and nothing else.
        let kept = if manifest_message.is_some() {
            "The manifest was left in place on purpose — it is the only list of the messages that are still there. "
                .to_string()
        } else if record.is_some() {
            "The local record was left in place on purpose — it is the only list of the messages that are still \
             there. "
                .to_string()
        } else {
            format!(
                "Nothing on this machine names the rest: reading {name} for {backup_id} is what found them, which is \
                 what running this again does. "
            )
        };
        bail!(
            "Removed {} of {} of {backup_id}, then Telegram refused: {err}. {kept}Run the same command again to \
             finish.",
            removed.load(Ordering::SeqCst),
            plural(chunk_ids.len() as u64, "chunk message")
        );
    }

    if loud {
        deps.err("\n");
    }

    // Only now: the manifest is the only index of the ids above. Anything that failed before
    // this line left the way back intact, and running delete again picks up from there.
    if let Some(manifest_id) = manifest_id
        && let Err(err) = delete_messages(
            client,
            chat,
            &[manifest_id],
            &retry,
            MESSAGE_BATCH_SIZE,
            None,
        )
        .await
    {
        bail!(
            "Removed every chunk message of {backup_id}, but Telegram refused to remove its manifest: {err}. Run the \
             same command again to finish."
        );
    }

    if let Some(record) = record {
        clear_state(&record.key, &deps.config_dir)?;
    }

    // A restore record now names messages nobody can fetch. The .partial stays — it is the
    // user's data — but it is named, since nothing can finish it now.
    let mut stranded = Vec::new();
    for found in find_restores(backup_id, &deps.config_dir)? {
        clear_restore(&found.key, &deps.config_dir)?;
        if let Some(Value::String(target)) = found.record.get("target") {
            let partial = format!("{target}.partial");
            if std::fs::metadata(&partial).is_ok() {
                stranded.push(partial);
            }
        }
    }

    // "Done" claims nothing of this backup is left; only a walk that reached a floor earns it.
    let lead = if walk.complete {
        "Done. Removed"
    } else {
        "Removed"
    };
    let count = plural(chunk_ids.len() as u64, "chunk message");

    if manifest_id.is_some() {
        deps.log(&format!(
            "\n{lead} {backup_id} from {name}: {count} and its manifest."
        ));
        if record.is_some() {
            deps.log("The local record of this backup was removed too.");
        }
    } else if record.is_some() {
        deps.log(&format!(
            "\n{lead} {count} from {name} and dropped the local record of {backup_id}."
        ));
    } else {
        deps.log(&format!("\n{lead} {count} of {backup_id} from {name}."));
    }

    if !strays.is_empty() {
        deps.log(&format!(
            "That includes {}, found by reading {name}.",
            stray_chunks(strays.len())
        ));
    }

    if !walk.complete {
        deps.log(&format!(
            "telstore read the newest {} documents of {name} without reaching the start of this backup, so it \
             cannot say that was all of it. Anything of {backup_id} still there carries that id in its file name, \
             which is what Telegram's own search reads.",
            walk.read
        ));
    }

    for partial in &stranded {
        deps.log(&format!(
            "{partial} is a half-finished restore of this backup. Nothing can finish it now — delete it when you \
             want the space back."
        ));
    }

    Ok(Deleted {
        id: backup_id.to_string(),
        chunks: chunk_ids.len(),
        manifest_deleted: manifest_id.is_some(),
        state_cleared: record.is_some(),
        strays: strays.len(),
        complete: walk.complete,
    })
}

/// One backup on its own: its own wording, its own question, its own error.
pub async fn run_delete_with(
    backup_id: &str,
    options: &Options,
    deps: &Deps,
    knobs: &Knobs,
) -> Result<Deleted> {
    let prepared = prepare(backup_id, options, deps)?;
    let client = deps.connect(&prepared.config, prepared.verbose).await?;
    let result = delete_on(&*client, backup_id, &prepared, options.yes, deps, knobs).await;
    close_quietly(&*client).await;
    result
}

pub async fn run_deletes(ids: &[String], options: &Options, deps: &Deps) -> Result<Batch> {
    run_deletes_with(ids, options, deps, &Knobs::real(deps)).await
}

struct Row {
    id: String,
    manifest: Option<Value>,
    record: Option<Found>,
}

/// `telstore delete a b c` is three deletes guarded by one question, so every id is looked up
/// before it is asked: an id nothing knows about refuses the whole run rather than half of it.
pub async fn run_deletes_with(
    ids: &[String],
    options: &Options,
    deps: &Deps,
    knobs: &Knobs,
) -> Result<Batch> {
    if ids.len() == 1 {
        run_delete_with(&ids[0], options, deps, knobs).await?;
        return Ok(Batch { failed: 0 });
    }

    if let Some(duplicate) = ids
        .iter()
        .enumerate()
        .find(|(i, id)| ids.iter().position(|x| x == *id) != Some(*i))
    {
        bail!(
            "{} is named twice. Deleting one backup twice does nothing the first pass did not already do — name it \
             once.",
            duplicate.1
        );
    }

    let config = load_config(&deps.config_dir)?;
    assert_logged_in(&config)?;
    let settings = resolve_settings(
        &options.overrides(),
        &config,
        &display(&config_file(&deps.config_dir)),
    )?;
    let chat = require_chat(&settings)?;

    let client = deps.connect(&config, settings.verbose).await?;
    let outcome = batch_on(&client, ids, options, deps, knobs, &chat).await;
    close_quietly(&*client).await;
    let results = outcome?;

    let failed = results.iter().filter(|(_, r)| r.is_err()).count();

    deps.log("");
    for line in summary_lines(&results, failed) {
        deps.log(&line);
    }

    Ok(Batch { failed })
}

async fn batch_on(
    client: &Client,
    ids: &[String],
    options: &Options,
    deps: &Deps,
    knobs: &Knobs,
    chat: &str,
) -> Result<Vec<(String, Result<Deleted, String>)>> {
    let mut rows = Vec::new();
    let mut unknown = Vec::new();

    for backup_id in ids {
        let message = find_manifest_message(&**client, chat, backup_id).await?;
        let mut records = find_states(backup_id, &deps.config_dir)?;

        if message.is_none() && records.is_empty() {
            unknown.push(backup_id.clone());
            continue;
        }

        // A manifest too damaged to read costs the row its name and size, not the run: the
        // delete itself refuses one that cannot name its message ids.
        let mut manifest = None;
        if let Some(doc) = &message
            && let Ok(bytes) = read_message_bytes(&**client, doc).await
        {
            manifest = parse_manifest_json(&bytes).ok().filter(truthy);
        }

        let record = if records.is_empty() {
            None
        } else {
            Some(records.remove(0))
        };
        rows.push(Row {
            id: backup_id.clone(),
            manifest,
            record,
        });
    }

    if !unknown.is_empty() {
        // "No manifest for it", not "not found": a batch does not walk the chat for chunks
        // nothing names, and saying which is which keeps the sentence true.
        bail!(
            "Nothing was deleted: {} — no manifest for it in {}, and no local record of it on this machine either. \
             Check the ids with \"telstore list\". Deleting one id on its own also reads the chat for chunks nothing \
             names; a batch does not.",
            unknown.join(", "),
            chat_name(chat)
        );
    }

    if !options.yes {
        if !deps.interactive {
            bail!(
                "{} backups to delete, and no terminal to confirm that in. Run again with --yes to delete them \
                 without being asked.",
                ids.len()
            );
        }

        for line in listing_lines(&rows, chat) {
            deps.log(&line);
        }

        if !(deps.confirm)(&format!(
            "The chunks cannot be recovered. Delete all {}? [y/N] ",
            ids.len()
        ))? {
            bail!("Cancelled on request.");
        }
    }

    let mut results = Vec::new();
    let yes = Options {
        yes: true,
        ..options.clone()
    };

    for (index, backup_id) in ids.iter().enumerate() {
        if index > 0 {
            deps.log("");
        }
        deps.log(&format!("[{}/{}] {backup_id}", index + 1, ids.len()));

        // The question was asked about the whole list a moment ago.
        let outcome = match prepare(backup_id, &yes, deps) {
            Ok(prepared) => delete_on(&**client, backup_id, &prepared, true, deps, knobs).await,
            Err(err) => Err(err),
        };

        match outcome {
            Ok(deleted) => results.push((backup_id.clone(), Ok(deleted))),
            Err(err) => {
                let message = err.to_string();
                deps.err(&format!("\n{backup_id} failed: {message}\n"));
                results.push((backup_id.clone(), Err(message)));
            }
        }
    }

    Ok(results)
}

fn count_chunks(manifest: Option<&Value>, record: Option<&Found>) -> usize {
    if let Some(Value::Array(chunks)) = manifest.and_then(|m| m.get("chunks")) {
        return chunks.len();
    }
    match record.and_then(|r| r.record.get("done")) {
        Some(Value::Object(map)) => map.len(),
        Some(Value::Array(list)) => list.len(),
        _ => 0,
    }
}

/// What is about to be destroyed, spelled out before the one question that authorises it.
fn listing_lines(rows: &[Row], chat: &str) -> Vec<String> {
    let described: Vec<[String; 4]> = rows
        .iter()
        .map(|row| {
            let name = match &row.manifest {
                Some(m) => describe_name(m.get("name")),
                None => format!(
                    "{} (unfinished)",
                    describe_record(row.record.as_ref().map(|r| &r.record))
                ),
            };
            let size = match &row.manifest {
                Some(m) => describe_size(m.get("size")),
                None => UNKNOWN.into(),
            };
            let chunks = plural(
                count_chunks(row.manifest.as_ref(), row.record.as_ref()) as u64,
                "chunk",
            );
            [row.id.clone(), name, size, chunks]
        })
        .collect();

    let width = |k: usize| {
        described
            .iter()
            .map(|row| len16(&row[k]))
            .max()
            .unwrap_or(0)
    };
    let (id_width, name_width, size_width) = (width(0), width(1), width(2));

    let mut lines = vec![
        format!(
            "Deleting {} backups from {}",
            rows.len(),
            describe_chat(chat)
        ),
        String::new(),
    ];
    for row in &described {
        lines.push(format!(
            "  {}  {}  {}  {}",
            pad_end(&row[0], id_width),
            pad_end(&row[1], name_width),
            pad_start(&row[2], size_width),
            row[3]
        ));
    }
    lines.push(String::new());
    lines
}

/// Every id gets a line whether it worked or not.
fn summary_lines(results: &[(String, Result<Deleted, String>)], failed: usize) -> Vec<String> {
    let width = results.iter().map(|(id, _)| len16(id)).max().unwrap_or(0);
    let mut lines = vec![
        format!(
            "{} backups: {} deleted, {failed} failed.",
            results.len(),
            results.len() - failed
        ),
        String::new(),
    ];

    for (id, result) in results {
        let id = pad_end(id, width);
        lines.push(match result {
            Err(message) => format!("  {id}  failed: {message}"),
            Ok(d) => format!(
                "  {id}  {} removed{}{}{}",
                plural(d.chunks as u64, "chunk message"),
                if d.manifest_deleted {
                    " with its manifest"
                } else {
                    ""
                },
                if d.strays > 0 {
                    format!(", {} of them named by nothing on this machine", d.strays)
                } else {
                    String::new()
                },
                if d.complete {
                    ""
                } else {
                    " — telstore could not read far enough back to say that was all"
                }
            ),
        });
    }
    lines
}
