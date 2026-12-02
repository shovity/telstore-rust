//! `telstore <file>...`: each file becomes its own backup — chunks first, each recorded the moment
//! it lands so a second run resumes onto it, and the manifest last, only once every chunk is in
//! the chat and the file has not changed underneath the upload.

use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow, bail};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::caption::{
    Card, MAX_HINT_LENGTH, chunk_caption, has_control_character, manifest_caption, parse_note,
    terminal_safe,
};
use crate::chunking::plan_chunks;
use crate::cipher::{
    ChunkCipher, Keys, derive_keys, new_iv, new_salt, password_check, seal_manifest,
};
use crate::cli::Options;
use crate::commands::{Batch, Deps};
use crate::config::{config_file, display, load_config};
use crate::js::{
    iso_string, json_number, len16, mtime_ms, now_ms, number_string, pad_end, pad_start, quote,
    safe_integer, stringify, value_string,
};
use crate::manifest::{
    ChunkEntry, NewManifest, build_manifest, chunk_file_name, is_hex, js_basename,
    manifest_file_name, new_backup_id, serialize_manifest,
};
use crate::password::NewPassword;
use crate::progress::{Progress, format_bytes, format_duration};
use crate::retry::OnRetry;
use crate::session::assert_logged_in;
use crate::settings::{Source, require_chat, resolve_settings};
use crate::sources::expand_sources;
use crate::state::{
    MAX_STATES, Record, clear_state, encrypted_state_key, load_state, mark_chunk_done,
    prune_states, save_state, state_file, state_key,
};
use crate::text::{Finished, describe_chat};
use crate::tg::{Client, InputFile, Telegram, close_quietly, send_bytes};
use crate::uploader::{RangeOptions, Transform, upload_range};

/// Above this the wait is spelled out, per spec §8.
pub const LONG_WAIT_MS: u64 = 60_000;

/// A transient error that clears on the next try is not news; by the third retry the trouble
/// has outlived two backoffs and is worth saying out loud.
pub const ANNOUNCE_AFTER_ATTEMPT: u32 = 3;

/// The retry wording, shared with the stream upload so the two never drift apart. A silent
/// FLOOD_WAIT_3600 leaves someone staring at a frozen bar for an hour, so long waits are always
/// announced, and so is an attempt that itself took a minute to fail.
pub fn on_retry_for(deps: &Deps) -> OnRetry {
    let warn = deps.write_err.clone();
    Arc::new(
        move |err: &anyhow::Error, attempt: u32, delay_ms: u64, elapsed_ms: u64| {
            if delay_ms > LONG_WAIT_MS {
                warn(&format!(
                    "\nTelegram wants {} of waiting before the next send ({err}). telstore is waiting and will carry on by \
                 itself, leave it running.\n",
                    format_duration(delay_ms as f64 / 1000.0)
                ));
                return;
            }

            if attempt < ANNOUNCE_AFTER_ATTEMPT && elapsed_ms < LONG_WAIT_MS {
                return;
            }

            warn(&format!(
                "\nTemporary error ({err}), retry {attempt} in {}.\n",
                format_duration(delay_ms as f64 / 1000.0)
            ));
        },
    )
}

/// A chunk whose parts are already uploaded, sent as a document under this exact file name.
/// Shared with the stream upload: one definition of what telstore puts in the chat.
pub async fn send_chunk(
    client: &dyn Telegram,
    chat: &str,
    input_file: &InputFile,
    file_name: &str,
    caption: &str,
) -> Result<i32> {
    client
        .send_document(chat, input_file, file_name, caption)
        .await
}

/// A manifest: small bytes uploaded in one piece and sent as a document under this exact name.
pub async fn send_manifest(
    client: &dyn Telegram,
    chat: &str,
    bytes: &[u8],
    file_name: &str,
    caption: &str,
) -> Result<i32> {
    send_bytes(client, chat, bytes, file_name, caption).await
}

/// JavaScript truthiness of a JSON field.
pub(crate) fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// A field as a template literal prints it, `undefined` when absent.
fn tpl(value: Option<&Value>) -> String {
    value
        .map(value_string)
        .unwrap_or_else(|| "undefined".into())
}

/// A record as the upload reads it: absent when falsy, and a truthy non-object reads as one
/// with no fields (every property of it is `undefined`).
fn load_record(key: &str, config_dir: &std::path::Path) -> Result<Option<Record>> {
    let value = load_state(key, config_dir)?;
    if !truthy(value.as_ref()) {
        return Ok(None);
    }
    Ok(Some(match value {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    }))
}

fn done_entry(state: &Record, i: u64) -> Option<&Value> {
    state
        .get("done")
        .and_then(|d| d.as_object())
        .and_then(|d| d.get(&i.to_string()))
        .filter(|v| truthy(Some(v)))
}

/// `--note quarterly accounts` reaches telstore as a note and a file. Said only when the note
/// is still one word and a file was named after the flag; otherwise the name is simply wrong.
fn split_note_hint(note: Option<&str>, files_after_note: bool) -> String {
    let Some(note) = note else {
        return String::new();
    };
    if note.is_empty() || !files_after_note || note.chars().any(crate::js::is_js_space) {
        return String::new();
    }
    format!(
        " This run also carries --note {}: a note with spaces in it has to be quoted, or the shell hands every word \
         after the first to telstore as another file. Write it as --note \"the whole note\".",
        quote(note)
    )
}

fn stat_error(err: std::io::Error, abs_path: &str) -> anyhow::Error {
    anyhow!(
        "{}: {err}, stat '{abs_path}'",
        crate::sources::io_code(&err)
    )
}

/// What telstore reads the bytes from; one wording for a missing file however it was named.
fn stat_source(
    abs_path: &str,
    note: Option<&str>,
    files_after_note: bool,
) -> Result<std::fs::Metadata> {
    let meta = match std::fs::metadata(abs_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            bail!(
                "File does not exist: {abs_path}.{}",
                split_note_hint(note, files_after_note)
            )
        }
        Err(err) => return Err(stat_error(err, abs_path)),
    };
    if !meta.is_file() {
        bail!("{abs_path} is not a file.");
    }
    Ok(meta)
}

const ABANDON: &str =
    "which leaves the chunks already sent sitting in the chat with nothing to point at them.";

/// The plaintext hashes the seal carries, from the record that collected them. A record that lost
/// one cannot produce a manifest that decrypts.
fn plain_hashes_of(state: &Record, count: u64, file: &str) -> Result<Vec<String>> {
    (0..count)
        .map(|i| {
            let entry = done_entry(state, i);
            let iv = entry.and_then(|e| e.get("iv")).and_then(|v| v.as_str());
            let plain = entry.and_then(|e| e.get("plainSha256")).and_then(|v| v.as_str());
            match (iv, plain) {
                (Some(iv), Some(plain)) if is_hex(iv, 16) && is_hex(plain, 64) => Ok(plain.to_string()),
                _ => bail!(
                    "The record of this unfinished backup has no encryption details for chunk {}, so telstore cannot \
                     write a manifest that decrypts it. {file} is damaged — delete it and run again to start a new \
                     backup, {ABANDON}",
                    i + 1
                ),
            }
        })
        .collect()
}

/// The manifest's chunk list holds exactly what the record says, field by field, absent fields
/// left absent — the way the original spreads the record into the manifest.
pub(crate) fn manifest_from_record(mut base: NewManifest, state: &Record, count: u64) -> Value {
    let encrypted = base.enc.is_some();
    base.chunks = (0..count)
        .map(|i| ChunkEntry {
            i,
            msg_id: Value::Null,
            size: 0,
            sha256: String::new(),
            iv: None,
        })
        .collect();
    let mut manifest = build_manifest(base);
    if let Some(Value::Array(list)) = manifest.get_mut("chunks") {
        for (i, slot) in list.iter_mut().enumerate() {
            let entry = done_entry(state, i as u64);
            let field = |name: &str| entry.and_then(|e| e.get(name)).cloned();
            let mut out = Map::new();
            out.insert("i".into(), Value::from(i as u64));
            let mut names = vec!["msgId", "size", "sha256"];
            if encrypted {
                names.push("iv");
            }
            for name in names {
                if let Some(value) = field(name) {
                    out.insert(name.into(), value);
                }
            }
            *slot = Value::Object(out);
        }
    }
    manifest
}

/// `{ salt, hint? }`: what of the encryption the manifest carries in the open.
pub(crate) fn manifest_enc(enc: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert(
        "salt".into(),
        enc.get("salt").cloned().unwrap_or(Value::Null),
    );
    if truthy(enc.get("hint")) {
        out.insert("hint".into(), enc["hint"].clone());
    }
    out
}

/// The card a manifest is captioned with.
pub(crate) fn card_caption(manifest: &Value, encrypted: bool) -> String {
    let text = |name: &str| manifest.get(name).and_then(|v| v.as_str()).unwrap_or("");
    let chunks = manifest
        .get("chunks")
        .and_then(|v| v.as_array())
        .map(|l| l.len() as u64)
        .unwrap_or(0);
    let hint = manifest
        .get("enc")
        .and_then(|e| e.get("hint"))
        .and_then(|h| h.as_str());
    manifest_caption(&Card {
        id: text("id"),
        name: text("name"),
        size: manifest.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
        chunks,
        created_at: text("createdAt"),
        note: manifest.get("note").and_then(|v| v.as_str()),
        encrypted,
        hint,
    })
}

/// The encryption hook for one chunk: the plaintext is hashed on its way through, then encrypted
/// in place.
pub(crate) fn encrypting(cipher: ChunkCipher) -> (Transform, Arc<Mutex<Sha256>>) {
    let plain = Arc::new(Mutex::new(Sha256::new()));
    let hasher = plain.clone();
    let transform: Transform = Arc::new(move |bytes: &mut [u8], at: u64| {
        hasher.lock().unwrap().update(&*bytes);
        cipher.apply(bytes, at);
    });
    (transform, plain)
}

pub(crate) fn finish_hash(plain: &Arc<Mutex<Sha256>>) -> String {
    hex::encode(plain.lock().unwrap().clone().finalize())
}

/// What a batch hands each file: where the note sat, the password asked once, and the one
/// connection every file shares.
pub struct UploadContext<'a> {
    pub files_after_note: bool,
    pub secret: Option<&'a NewPassword>,
    /// `Some` in a batch: the connection is made on first use, kept here, and closed by the batch.
    pub shared: Option<&'a mut Option<Client>>,
}

#[derive(Debug, Clone)]
pub struct Uploaded {
    pub id: String,
    pub chunks: u64,
}

/// One file, one backup. Resumes onto a record of the same path, size and mtime.
pub async fn run_upload(
    file_path: &str,
    options: &Options,
    deps: &Deps,
    ctx: UploadContext<'_>,
) -> Result<Uploaded> {
    let UploadContext {
        files_after_note,
        secret,
        shared,
    } = ctx;
    let config_dir = &deps.config_dir;
    let abs_path = crate::state::resolve(file_path)
        .to_string_lossy()
        .into_owned();

    // The note goes into the manifest, which goes out last: refused here, not after an hour of
    // chunks.
    let note = parse_note(options.note.as_deref())?;

    let stat = stat_source(&abs_path, note.as_deref(), files_after_note)?;
    let size = stat.len();
    let mtime = mtime_ms(&stat);

    let config = load_config(config_dir)?;
    let settings = resolve_settings(
        &options.overrides(),
        &config,
        &display(&config_file(config_dir)),
    )?;
    let chat = require_chat(&settings)?;
    let concurrency = settings.upload_concurrency;

    let encrypt = options.encrypt;

    // An encrypted record lives under a key an older build cannot find; the other key is read
    // only to refuse.
    let plain_key = state_key(&abs_path, size, mtime);
    let encrypted_key = encrypted_state_key(&abs_path, size, mtime);
    let key = if encrypt {
        encrypted_key.clone()
    } else {
        plain_key.clone()
    };
    let other_key = if encrypt {
        plain_key.clone()
    } else {
        encrypted_key.clone()
    };

    let mut state = load_record(&key, config_dir)?;
    let other = load_record(&other_key, config_dir)?;

    // A record whose kind disagrees with where it is filed was not written by this build, so
    // neither kind is trusted to say which way the backup goes.
    let filed = [
        (&plain_key, if encrypt { &other } else { &state }, false),
        (&encrypted_key, if encrypt { &state } else { &other }, true),
    ];
    for (filed_under, record, encrypted) in filed {
        if let Some(record) = record {
            let says = truthy(record.get("enc"));
            if says != encrypted {
                bail!(
                    "The record of this unfinished backup says it is {}encrypted but is filed where {} one belongs, \
                     so telstore cannot tell how the chunks already sent went up. {} is damaged — delete it and run \
                     again to start a new backup, {ABANDON}",
                    if says { "" } else { "not " },
                    if says { "a plain" } else { "an encrypted" },
                    display(&state_file(filed_under, config_dir))
                );
            }
        }
    }

    // The chunks already in the chat decide whether this backup is encrypted; carrying on the
    // other way would mix plaintext and ciphertext in one backup.
    if let Some(other) = &other {
        let file = display(&state_file(&other_key, config_dir));
        if truthy(other.get("enc")) {
            bail!(
                "This unfinished backup is encrypted, and this run has no --encrypt. Run again with --encrypt to \
                 carry on, or delete {file} and run again to start a new backup, {ABANDON}"
            );
        }
        bail!(
            "This unfinished backup is not encrypted, and this run asks for --encrypt — the chunks already in {} went \
             up as they are. Run again without --encrypt to carry on, or delete {file} and run again to start a new, \
             encrypted backup, {ABANDON}",
            tpl(other.get("chat"))
        );
    }

    // The chunks already sent cannot be re-cut, so only a --chunk-size flag that disagrees is a
    // refusal; a configured size quietly yields to the backup's own.
    if let Some(record) = &state
        && settings.source("chunkSize")? == Source::Flag
        && safe_integer(record.get("chunkSize")) != Some(settings.chunk_size as i64)
    {
        let recorded = record
            .get("chunkSize")
            .and_then(|v| v.as_f64())
            .unwrap_or(f64::NAN);
        bail!(
            "This unfinished backup is cut into {} chunks, but --chunk-size asks for {} — the chunks already in {} \
             cannot be re-cut. Run again without --chunk-size to carry on, or delete {} and run again to start a new \
             backup, {ABANDON}",
            format_bytes(recorded),
            format_bytes(settings.chunk_size as f64),
            tpl(record.get("chat")),
            display(&state_file(&key, config_dir))
        );
    }

    let chunk_size = match &state {
        None => settings.chunk_size,
        Some(record) => match safe_integer(record.get("chunkSize")) {
            Some(n) if n >= 1 => n as u64,
            // Named as a damaged record, not as a --chunk-size nobody passed.
            _ => bail!(
                "The record of this unfinished backup gives a chunk size of {}, which cannot be used. {} is damaged — \
                 delete it and run again to start a new backup, {ABANDON}",
                stringify(record.get("chunkSize")),
                display(&state_file(&key, config_dir))
            ),
        },
    };

    let chunks = plan_chunks(size, chunk_size)?;
    let total = chunks.len() as u64;

    if let Some(record) = &state
        && record.get("chat") != Some(&Value::String(chat.clone()))
    {
        let recorded = tpl(record.get("chat"));
        bail!(
            "This unfinished backup is going to {recorded}, but the current command targets {chat} — a single backup \
             cannot be split across two destinations. Run again with --chat {recorded} to carry on sending there, or \
             delete {} and run again to start a new backup in {chat}.",
            display(&state_file(&key, config_dir))
        );
    }

    let mut keys: Option<Keys> = None;
    let mut enc: Option<Map<String, Value>> = None;

    if encrypt && let Some(record) = &state {
        let recorded = record.get("enc").and_then(|e| e.as_object());
        let salt = recorded
            .and_then(|e| e.get("salt"))
            .and_then(|v| v.as_str())
            .filter(|s| is_hex(s, 32));
        let check = recorded
            .and_then(|e| e.get("check"))
            .and_then(|v| v.as_str());
        // The hint goes into the manifest, and restore refuses one that is not text, too long or
        // carrying a control character: caught here it is a damaged record.
        let hint_ok = match recorded.and_then(|e| e.get("hint")) {
            None => true,
            Some(Value::String(h)) => len16(h) <= MAX_HINT_LENGTH && !has_control_character(h),
            Some(_) => false,
        };
        let (Some(recorded), Some(salt), Some(check), true) = (recorded, salt, check, hint_ok)
        else {
            bail!(
                "The record of this unfinished backup says it is encrypted but does not carry what is needed to carry \
                 on encrypting it. {} is damaged — delete it and run again to start a new backup, {ABANDON}",
                display(&state_file(&key, config_dir))
            );
        };

        // Asked again rather than kept; the check refuses a different password, which would put
        // two keys into one backup.
        let password = match secret {
            Some(secret) => secret.password.clone(),
            None => {
                let hint = match recorded.get("hint") {
                    Some(h) if truthy(Some(h)) => {
                        format!(" (hint: {})", terminal_safe(&value_string(h)))
                    }
                    _ => String::new(),
                };
                (deps.read_secret)(&format!("Password for {}{hint}: ", tpl(record.get("id"))))?
            }
        };

        let derived = derive_keys(&password, salt)?;
        if password_check(&derived) != check {
            bail!(
                "That is not the password backup {} was started with, and the chunks already in {} are encrypted with \
                 that one. Run again and type the first password, or delete {} and run again to start a new backup, \
                 {ABANDON}",
                tpl(record.get("id")),
                tpl(record.get("chat")),
                display(&state_file(&key, config_dir))
            );
        }

        keys = Some(derived);
        enc = Some(recorded.clone());
    } else if encrypt {
        // Before the record and the connection: a run that cannot get a password has done nothing.
        let asked;
        let chosen = match secret {
            Some(secret) => secret,
            None => {
                asked = (deps.ask_new_password)()?;
                &asked
            }
        };
        let salt = new_salt();
        let derived = derive_keys(&chosen.password, &salt)?;
        let mut map = Map::new();
        map.insert("salt".into(), Value::from(salt));
        map.insert("check".into(), Value::from(password_check(&derived)));
        if let Some(hint) = chosen.hint.as_deref().filter(|h| !h.is_empty()) {
            map.insert("hint".into(), Value::from(hint));
        }
        keys = Some(derived);
        enc = Some(map);
    }

    let mut state = match state.take() {
        Some(record) => record,
        None => {
            let mut record = Record::new();
            record.insert("id".into(), Value::from(new_backup_id()));
            record.insert("chat".into(), Value::from(chat.clone()));
            record.insert("path".into(), Value::from(abs_path.clone()));
            record.insert("size".into(), Value::from(size));
            record.insert("mtimeMs".into(), json_number(mtime));
            record.insert("chunkSize".into(), Value::from(chunk_size));
            if let Some(enc) = &enc {
                record.insert("enc".into(), Value::Object(enc.clone()));
            }
            record.insert("done".into(), Value::Object(Map::new()));
            save_state(&key, &record, config_dir)?;

            // Only a new backup grows the directory. Said even when nothing else is: this drops the
            // only record of someone else's chunks.
            for gone in prune_states(config_dir, MAX_STATES)? {
                deps.err(&format!(
                    "\nDropped the record of unfinished backup {}: telstore keeps the {MAX_STATES} most recent. The \
                     chunks it sent are still in {}, searchable by that id, but that backup can no longer be resumed.\n",
                    tpl(gone.get("id")),
                    tpl(gone.get("chat"))
                ));
            }
            record
        }
    };

    let id = tpl(state.get("id"));
    crate::interrupt::set_backup_id(&id);

    let retry = deps.retry.with_on_retry(on_retry_for(deps));

    deps.log(&format!("Backup {id}"));
    deps.log(&format!(
        "File   {abs_path} ({}, {total} chunks)",
        format_bytes(size as f64)
    ));
    if let Some(enc) = &enc {
        deps.log(&format!("Lock   encrypted{}", hint_suffix(enc)));
    }
    deps.log(&format!("To     {}\n", describe_chat(&chat)));

    let (client, owned) = match shared {
        Some(slot) => {
            if slot.is_none() {
                *slot = Some(deps.connect(&config, settings.verbose).await?);
            }
            (slot.as_ref().unwrap().clone(), false)
        }
        None => (deps.connect(&config, settings.verbose).await?, true),
    };

    let result = async {
        // Everything already in the chat is reported before the bar exists, so these lines do
        // not land on the line the bar keeps returning to.
        let mut pending = Vec::new();
        for chunk in &chunks {
            if done_entry(&state, chunk.i).is_some() {
                deps.log(&format!("Chunk {}/{total} already uploaded, skipping.", chunk.i + 1));
                continue;
            }
            pending.push(*chunk);
        }

        // A run that only failed to send the manifest draws no bar at all.
        if let Some(first) = pending.first() {
            let remaining: u64 = pending.iter().map(|c| c.length).sum();
            // Chunks a previous run sent count towards the bar but not towards the speed.
            let progress =
                Progress::new(size, size - remaining, &format!("Chunk {}/{total}", first.i + 1), deps.write_err.clone());

            let sent = async {
                for chunk in &pending {
                    progress.set_label(&format!("Chunk {}/{total}", chunk.i + 1));

                    let file_name = chunk_file_name(&id, chunk.i);
                    let handle = std::fs::File::open(&abs_path)?;

                    // A fresh iv per attempt at this chunk, never derived from the index.
                    let iv = keys.as_ref().map(|_| new_iv());
                    let mut options = RangeOptions::new(chunk.offset, chunk.length, file_name.clone());
                    options.concurrency = concurrency;
                    options.part_size = deps.part_size;
                    options.retry = retry.clone();
                    let bar = progress.clone();
                    options.on_progress = Some(Arc::new(move |n| bar.advance(n)));
                    let mut plain = None;
                    if let (Some(keys), Some(iv)) = (&keys, &iv) {
                        let (transform, hasher) = encrypting(ChunkCipher::new(&keys.chunk_key, iv)?);
                        options.transform = Some(transform);
                        plain = Some(hasher);
                    }

                    let uploaded = upload_range(&*client, &handle, options).await?;

                    let message_id = send_chunk(
                        &*client,
                        &chat,
                        &uploaded.input_file,
                        &file_name,
                        &chunk_caption(&id, chunk.i + 1, Some(total)),
                    )
                    .await?;

                    let mut entry = Record::new();
                    entry.insert("msgId".into(), Value::from(message_id));
                    entry.insert("size".into(), Value::from(chunk.length));
                    entry.insert("sha256".into(), Value::from(uploaded.sha256));
                    if let (Some(iv), Some(plain)) = (iv, plain) {
                        entry.insert("iv".into(), Value::from(iv));
                        entry.insert("plainSha256".into(), Value::from(finish_hash(&plain)));
                    }
                    mark_chunk_done(&key, &mut state, chunk.i, entry, config_dir)?;
                }
                Ok::<_, anyhow::Error>(())
            }
            .await;

            // A send that fails must not leave "Error: ..." printed over the bar's own line.
            progress.finish();
            sent?;
        }

        // A file overwritten mid-upload would make the manifest describe a hybrid that never
        // existed, and every sha256 would still match.
        let after = std::fs::metadata(&abs_path).map_err(|err| stat_error(err, &abs_path))?;
        let after_mtime = mtime_ms(&after);
        if after.len() != size || after_mtime != mtime {
            bail!(
                "{abs_path} changed during the upload (size {size} → {}, mtime {} → {}). This backup mixes old and new \
                 data and cannot be trusted — telstore is not sending the manifest. Wait until the file settles, then \
                 run again to create a new backup.",
                after.len(),
                number_string(mtime),
                number_string(after_mtime)
            );
        }

        let mut manifest = manifest_from_record(
            NewManifest {
                id: &id,
                name: &js_basename(&abs_path),
                size,
                chunk_size,
                created_at: iso_string(now_ms()),
                note: note.as_deref(),
                enc: enc.as_ref().map(manifest_enc),
                chunks: Vec::new(),
            },
            &state,
            total,
        );

        if let Some(keys) = &keys {
            let hashes = plain_hashes_of(&state, total, &display(&state_file(&key, config_dir)))?;
            manifest = seal_manifest(&manifest, keys, &hashes);
        }

        send_manifest(
            &*client,
            &chat,
            &serialize_manifest(&manifest),
            &manifest_file_name(&id),
            &card_caption(&manifest, keys.is_some()),
        )
        .await?;

        clear_state(&key, config_dir)?;

        deps.log(&format!("\nDone. Restore with:\n  telstore restore {id}"));

        Ok(Uploaded { id: id.clone(), chunks: total })
    }
    .await;

    if owned {
        close_quietly(&*client).await;
    }

    result
}

pub(crate) fn hint_suffix(enc: &Map<String, Value>) -> String {
    match enc.get("hint") {
        Some(h) if truthy(Some(h)) => format!(" (hint: {})", terminal_safe(&value_string(h))),
        _ => String::new(),
    }
}

struct FileResult {
    path: String,
    outcome: std::result::Result<Uploaded, String>,
}

/// `telstore a b c` is three backups sharing one connection: each file keeps its own id,
/// manifest and resumable record, exactly as three runs would have.
pub async fn run_uploads(
    paths: &[String],
    options: &Options,
    files_after_note: bool,
    deps: &Deps,
) -> Result<Batch> {
    // One note covers the whole run, so a bad one is one mistake, not one failed row per file.
    let note = parse_note(options.note.as_deref())?;

    let (found, skipped) = expand_sources(paths)?;
    let paths: Vec<String> = found
        .iter()
        .map(|p| crate::state::resolve(p).to_string_lossy().into_owned())
        .collect();

    // Something inside a named folder that is not going up is said, not quietly missing.
    let folders: Vec<String> = skipped
        .iter()
        .filter(|e| e.reason == "directory")
        .map(|e| js_basename(&e.path))
        .collect();
    if !folders.is_empty() {
        deps.err(&format!(
            "\ntelstore reads one level down, so these folders were left alone: {}. Name one of them to upload what is \
             inside it.\n",
            folders.join(", ")
        ));
    }
    for entry in &skipped {
        if entry.reason != "directory" {
            deps.err(&format!(
                "\n{} was skipped: {}.\n",
                entry.path, entry.reason
            ));
        }
    }

    // A single file reads exactly as it always did: no heading, no question, no summary, and an
    // error that reaches the caller.
    if paths.len() == 1 {
        run_upload(
            &paths[0],
            options,
            deps,
            UploadContext {
                files_after_note,
                secret: None,
                shared: None,
            },
        )
        .await?;
        return Ok(Batch { failed: 0 });
    }

    // Everything knowable before the first byte is settled here, once for the batch.
    if let Some((_, duplicate)) = paths
        .iter()
        .enumerate()
        .find(|(i, p)| paths.iter().position(|q| q == *p) != Some(*i))
    {
        bail!(
            "{duplicate} is named twice — a folder or a pattern can pick up a file that was named on its own as well. \
             Uploading one file twice would make two backups of the same bytes, each with its own id: name it once, or \
             run telstore again afterwards if a second copy is really what you want."
        );
    }

    let config = load_config(&deps.config_dir)?;
    // Checked here, not left to the first connect: from inside the loop it would arrive once per
    // file, each with a record already written.
    assert_logged_in(&config)?;

    let settings = resolve_settings(
        &options.overrides(),
        &config,
        &display(&config_file(&deps.config_dir)),
    )?;
    let chat = require_chat(&settings)?;

    let mut sizes = Vec::new();
    for abs_path in &paths {
        sizes.push(stat_source(abs_path, note.as_deref(), files_after_note)?.len());
    }

    // The last moment "23 files, 180 GB, to @family_photos" is still a question.
    if !options.yes {
        if !deps.interactive {
            bail!(
                "{} files to upload, and no terminal to confirm that in. Run again with --yes to upload them without \
                 being asked.",
                paths.len()
            );
        }
        for line in listing_lines(&paths, &sizes, &chat) {
            deps.log(&line);
        }
        if !(deps.confirm)(&format!("Upload these {} files? [y/N] ", paths.len()))? {
            bail!("Cancelled on request.");
        }
    }

    // Once, after the list is confirmed. Every file still gets a salt of its own.
    let secret = if options.encrypt {
        Some((deps.ask_new_password)()?)
    } else {
        None
    };

    let mut shared: Option<Client> = None;
    let mut results = Vec::new();

    for (index, abs_path) in paths.iter().enumerate() {
        if index > 0 {
            deps.log("");
        }
        deps.log(&format!(
            "[{}/{}] {}",
            index + 1,
            paths.len(),
            js_basename(abs_path)
        ));

        let ctx = UploadContext {
            files_after_note,
            secret: secret.as_ref(),
            shared: Some(&mut shared),
        };
        // One file's trouble is that file's trouble: said now, named in the summary, and carried
        // out by the exit code.
        let outcome = match run_upload(abs_path, options, deps, ctx).await {
            Ok(done) => {
                crate::interrupt::push_finished(Finished {
                    path: abs_path.clone(),
                    id: done.id.clone(),
                });
                Ok(done)
            }
            Err(err) => {
                deps.err(&format!("\n{} failed: {err}\n", js_basename(abs_path)));
                Err(err.to_string())
            }
        };
        results.push(FileResult {
            path: abs_path.clone(),
            outcome,
        });
    }

    if let Some(client) = &shared {
        close_quietly(&**client).await;
    }

    let failed = results.iter().filter(|r| r.outcome.is_err()).count();

    deps.log("");
    for line in summary_lines(&results, failed) {
        deps.log(&line);
    }

    Ok(Batch { failed })
}

/// What the batch is about to do, in the shape the summary reports it afterwards.
fn listing_lines(paths: &[String], sizes: &[u64], chat: &str) -> Vec<String> {
    let names: Vec<String> = paths.iter().map(|p| js_basename(p)).collect();
    let amounts: Vec<String> = sizes.iter().map(|s| format_bytes(*s as f64)).collect();
    let width = names.iter().map(|n| len16(n)).max().unwrap_or(0);
    let amount_width = amounts.iter().map(|a| len16(a)).max().unwrap_or(0);
    let total: u64 = sizes.iter().sum();

    let mut lines = vec![
        format!(
            "{} files, {}, to {}",
            paths.len(),
            format_bytes(total as f64),
            describe_chat(chat)
        ),
        String::new(),
    ];
    for (name, amount) in names.iter().zip(&amounts) {
        lines.push(format!(
            "  {}  {}",
            pad_end(name, width),
            pad_start(amount, amount_width)
        ));
    }
    lines.push(String::new());
    lines
}

/// Every file gets a line whether it worked or not.
fn summary_lines(results: &[FileResult], failed: usize) -> Vec<String> {
    let width = results
        .iter()
        .map(|r| len16(&js_basename(&r.path)))
        .max()
        .unwrap_or(0);
    let uploaded = results.len() - failed;
    let mut lines = vec![
        format!(
            "{} files: {uploaded} uploaded, {failed} failed.",
            results.len()
        ),
        String::new(),
    ];

    for result in results {
        let name = pad_end(&js_basename(&result.path), width);
        match &result.outcome {
            Err(message) => lines.push(format!("  {name}  failed: {message}")),
            Ok(done) => lines.push(format!(
                "  {name}  {}  ({} chunk{})",
                done.id,
                done.chunks,
                if done.chunks == 1 { "" } else { "s" }
            )),
        }
    }

    if uploaded > 0 {
        lines.push(String::new());
        lines.push("Restore with: telstore restore <backup-id>".into());
    }
    lines
}
