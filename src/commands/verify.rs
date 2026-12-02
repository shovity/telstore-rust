//! `telstore verify <id>...`: asks the chat whether every chunk message a manifest names is
//! still there, with the file name and length it should have. Downloads nothing, so it cannot
//! prove the bytes inside, and says so.

use std::sync::Arc;

use anyhow::{Result, bail};
use serde_json::Value;

use crate::caption::terminal_safe;
use crate::cli::Options;
use crate::commands::{Batch, Deps};
use crate::config::{config_file, display, load_config};
use crate::js::{js_trim, len16, pad_end, quote, stringify};
use crate::manifest::{ManifestChunk, chunk_file_name, manifest_file_name, parse_manifest};
use crate::progress::{bytes, format_duration, plural};
use crate::session::assert_logged_in;
use crate::settings::{require_chat, resolve_settings};
use crate::text::{chat_name, describe_chat};
use crate::tg::{
    Doc, MESSAGE_BATCH_SIZE, Telegram, close_quietly, find_manifest_message, get_documents,
    read_message_bytes,
};

/// What one verify found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verified {
    pub id: String,
    pub chunks: usize,
    /// One line per damaged chunk.
    pub damaged: Vec<String>,
}

/// The file name is decoration that parse_manifest does not check; it is still text off a chat.
fn describe_name(name: Option<&Value>) -> String {
    match name {
        Some(Value::String(s)) if !js_trim(s).is_empty() => s.clone(),
        _ => "—".into(),
    }
}

/// What is wrong with one chunk, or None. The first failing check wins: a chunk is damaged or
/// it is not, and three complaints about one message would make "2 damaged" mean something else.
fn inspect(
    chunk: &ManifestChunk,
    message: Option<&Doc>,
    backup_id: &str,
    total: usize,
    chat: &str,
) -> Option<String> {
    let at = format!("Chunk {}/{total}", chunk.i + 1);
    let msg_id = chunk.msg_id_text();

    let Some(message) = message else {
        return Some(format!(
            "{at} is gone: message {msg_id} is no longer in {}.",
            chat_name(chat)
        ));
    };

    let Some(size) = message.size else {
        return Some(format!(
            "{at} is message {msg_id}, which has no file attached."
        ));
    };

    let wanted = chunk_file_name(backup_id, chunk.i);

    match message.file_name.as_deref() {
        None => {
            return Some(format!(
                "{at} is message {msg_id}, whose file carries no name; the manifest expects \"{wanted}\"."
            ));
        }
        Some(name) if name != wanted => {
            return Some(format!(
                "{at} is message {msg_id}, which carries the file name {} rather than \"{wanted}\".",
                quote(name)
            ));
        }
        _ => {}
    }

    if size != chunk.size {
        return Some(format!(
            "{at} is {size} bytes in the chat, the manifest records {}.",
            chunk.size
        ));
    }

    None
}

async fn verify_on(
    client: &dyn Telegram,
    backup_id: &str,
    chat: &str,
    deps: &Deps,
) -> Result<Verified> {
    // No progress bar here to bury, so a wait long enough to notice is announced at once.
    let warn = deps.write_err.clone();
    let retry = deps
        .retry
        .with_on_retry(Arc::new(move |err, attempt, delay_ms, _| {
            warn(&format!(
                "\nTemporary error ({err}), retry {attempt} in {}.\n",
                format_duration(delay_ms as f64 / 1000.0)
            ))
        }));

    let Some(manifest_message) = find_manifest_message(client, chat, backup_id).await? else {
        bail!(
            "No backup {backup_id} found in {}. Check the id with \"telstore list\", or use --chat to point at the \
             right chat.",
            chat_name(chat)
        );
    };

    // The full layout checks, not delete's lenient read: verify answers whether restore would
    // work, and restore would refuse a manifest that fails them.
    let manifest = parse_manifest(&read_message_bytes(client, &manifest_message).await?)?;

    // A body naming another backup describes somebody else's chunks; reporting those as this
    // backup's health is the one wrong answer this command can give.
    if let Some(id) = manifest.id_value()
        && id.as_str() != Some(backup_id)
    {
        bail!(
            "The manifest named {} describes backup {}, not {backup_id}. Its message ids point at another backup's \
             chunks, so telstore cannot say whether {backup_id} is still there.",
            manifest_file_name(backup_id),
            stringify(Some(id))
        );
    }

    let total = manifest.chunks.len();

    deps.log(&format!("Backup {backup_id}"));
    deps.log(&format!(
        "File   {} ({}, {})",
        describe_name(manifest.name_value()),
        bytes(manifest.size),
        plural(total as u64, "chunk")
    ));
    deps.log(&format!("In     {}", describe_chat(chat)));

    // Said, not checked: presence, name and length are the same for ciphertext.
    if manifest.is_encrypted() {
        let hint = manifest
            .enc
            .as_ref()
            .and_then(|e| e.hint.as_deref())
            .filter(|h| !h.is_empty());
        deps.log(&format!(
            "Lock   encrypted{}",
            hint.map(|h| format!(" (hint: {})", terminal_safe(h)))
                .unwrap_or_default()
        ));
    }
    deps.log("");

    // A backup at the chunk ceiling is a hundred requests; silence that long reads as a hang.
    let loud = total > MESSAGE_BATCH_SIZE;
    let warn = deps.write_err.clone();
    let on_batch = move |done: usize, all: usize| {
        if loud {
            warn(&format!("\rChecking chunk messages {done}/{all}…"));
        }
    };

    let ids: Vec<i32> = manifest
        .chunks
        .iter()
        .filter_map(ManifestChunk::msg_id)
        .collect();
    let found = get_documents(
        client,
        chat,
        &ids,
        &retry,
        MESSAGE_BATCH_SIZE,
        Some(&on_batch),
    )
    .await?;

    if loud {
        deps.err("\n");
    }

    let mut damaged = Vec::new();
    for chunk in &manifest.chunks {
        let message = chunk.msg_id().and_then(|id| found.get(&id));
        if let Some(fault) = inspect(chunk, message, backup_id, total, chat) {
            deps.log(&fault);
            damaged.push(fault);
        }
    }

    if !damaged.is_empty() {
        deps.log("");
        deps.log(&format!(
            "{} checked, {} damaged. This backup cannot be restored.",
            plural(total as u64, "chunk"),
            damaged.len()
        ));
    } else {
        deps.log(&format!(
            "{} present, at the {} the manifest records.",
            plural(total as u64, "chunk"),
            if total == 1 { "size" } else { "sizes" }
        ));
        deps.log("This does not download them, so it cannot prove their contents.");
        deps.log("");
        deps.log(&format!("Restore with: telstore restore {backup_id}"));
    }

    Ok(Verified {
        id: backup_id.to_string(),
        chunks: total,
        damaged,
    })
}

/// One backup: config, login, destination, then the chat.
async fn verify_one(
    backup_id: &str,
    options: &Options,
    deps: &Deps,
    shared: Option<&dyn Telegram>,
) -> Result<Verified> {
    let config = load_config(&deps.config_dir)?;
    let settings = resolve_settings(
        &options.overrides(),
        &config,
        &display(&config_file(&deps.config_dir)),
    )?;
    // The login before the destination, as list does.
    assert_logged_in(&config)?;
    let chat = require_chat(&settings)?;

    match shared {
        Some(client) => verify_on(client, backup_id, &chat, deps).await,
        None => {
            let client = deps.connect(&config, settings.verbose).await?;
            let result = verify_on(&*client, backup_id, &chat, deps).await;
            close_quietly(&*client).await;
            result
        }
    }
}

/// A backup fails whether it could not be looked up or was looked at and found broken: the
/// exit code answers "did the run find everything it was asked to check".
fn is_failure(result: &Result<Verified, String>) -> bool {
    match result {
        Err(_) => true,
        Ok(v) => !v.damaged.is_empty(),
    }
}

/// Like the other batches minus the question: verify removes nothing, so an id that fails
/// does not stop the ones after it.
pub async fn run_verifies(ids: &[String], options: &Options, deps: &Deps) -> Result<Batch> {
    if ids.len() == 1 {
        let result = verify_one(&ids[0], options, deps, None).await?;
        return Ok(Batch {
            failed: usize::from(!result.damaged.is_empty()),
        });
    }

    if let Some((_, duplicate)) = ids
        .iter()
        .enumerate()
        .find(|(i, id)| ids.iter().position(|x| x == *id) != Some(*i))
    {
        bail!(
            "{duplicate} is named twice. Checking one backup twice asks the chat the same question again — name it \
             once."
        );
    }

    let config = load_config(&deps.config_dir)?;
    assert_logged_in(&config)?;
    let settings = resolve_settings(
        &options.overrides(),
        &config,
        &display(&config_file(&deps.config_dir)),
    )?;
    require_chat(&settings)?;

    let client = deps.connect(&config, settings.verbose).await?;
    let mut results: Vec<(String, Result<Verified, String>)> = Vec::new();

    for (index, backup_id) in ids.iter().enumerate() {
        if index > 0 {
            deps.log("");
        }
        deps.log(&format!("[{}/{}] {backup_id}", index + 1, ids.len()));

        match verify_one(backup_id, options, deps, Some(&*client)).await {
            Ok(verified) => results.push((backup_id.clone(), Ok(verified))),
            Err(err) => {
                let message = err.to_string();
                deps.err(&format!("\n{backup_id} failed: {message}\n"));
                results.push((backup_id.clone(), Err(message)));
            }
        }
    }

    close_quietly(&*client).await;

    let failed = results.iter().filter(|(_, r)| is_failure(r)).count();

    deps.log("");
    for line in summary_lines(&results, failed) {
        deps.log(&line);
    }

    Ok(Batch { failed })
}

/// Every id gets a line whether it checked out or not.
fn summary_lines(results: &[(String, Result<Verified, String>)], failed: usize) -> Vec<String> {
    let width = results.iter().map(|(id, _)| len16(id)).max().unwrap_or(0);
    let mut lines = vec![
        format!(
            "{} backups: {} verified, {failed} failed.",
            results.len(),
            results.len() - failed
        ),
        String::new(),
    ];

    for (id, result) in results {
        let id = pad_end(id, width);
        lines.push(match result {
            Err(message) => format!("  {id}  failed: {message}"),
            Ok(v) if !v.damaged.is_empty() => format!(
                "  {id}  {} damaged",
                plural(v.damaged.len() as u64, "chunk")
            ),
            Ok(v) => format!("  {id}  {} present", plural(v.chunks as u64, "chunk")),
        });
    }
    lines
}
