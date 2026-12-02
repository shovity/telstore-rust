//! `telstore a.tar -- tar czf - ./a`: the backup's bytes are what the command writes, and the
//! name is a label. No length up front, so no resume and no re-stat: the child's exit code is
//! what stands between a truncated stream and a manifest. A stream cannot be resumed, so a run
//! that fails removes every message it sent.

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow, bail};
use serde_json::{Map, Value};
use tokio::sync::Notify;

use crate::caption::{chunk_caption, parse_note};
use crate::chunking::MAX_CHUNKS;
use crate::cipher::{ChunkCipher, Keys, derive_keys, new_iv, new_salt, seal_manifest};
use crate::cli::Options;
use crate::commands::upload::{
    card_caption, encrypting, finish_hash, hint_suffix, manifest_enc, manifest_from_record,
    on_retry_for, send_chunk, send_manifest,
};
use crate::commands::{Deps, Interrupted};
use crate::config::{config_file, display, load_config};
use crate::interrupt::Abort;
use crate::js::{iso_string, now_ms};
use crate::manifest::{
    NewManifest, chunk_file_name, manifest_file_name, new_backup_id, serialize_manifest,
};
use crate::progress::{Progress, format_bytes, plural};
use crate::settings::{require_chat, resolve_settings};
use crate::state::{
    MAX_STATES, Record, clear_state, mark_chunk_done, prune_states, save_state, stream_key,
    temp_dir_for,
};
use crate::stream::{ChunkReader, Pipe, discard_chunk_file, spawn_command};
use crate::text::{chat_name, delete_command, describe_chat};
use crate::tg::{Client, MESSAGE_BATCH_SIZE, close_quietly, delete_messages};
use crate::uploader::{RangeOptions, upload_range};

/// Receives the abort and the chat once the run has something a Ctrl-C must unwind.
pub type OnAbortable = Arc<dyn Fn(Abort, String) + Send + Sync>;

/// The knobs a test needs and the binary never sets.
#[derive(Clone)]
pub struct StreamOptions {
    pub max_chunks: u64,
    pub on_abortable: OnAbortable,
}

impl Default for StreamOptions {
    fn default() -> Self {
        Self {
            max_chunks: MAX_CHUNKS,
            on_abortable: Arc::new(|abort, chat| {
                crate::interrupt::set_abortable(Some(abort), Some(chat))
            }),
        }
    }
}

#[derive(Debug, Clone)]
pub struct StreamUploaded {
    pub id: String,
    pub chunks: u64,
    pub size: u64,
}

/// What Ctrl-C flips. The handler is synchronous, so it only sets the flag, wakes whatever is
/// waiting and kills the producer; the run itself notices, rolls back and returns `Interrupted`.
#[derive(Default)]
struct Stop {
    aborted: AtomicBool,
    notify: Notify,
    kill: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Stop {
    fn is_set(&self) -> bool {
        self.aborted.load(Ordering::SeqCst)
    }

    fn trigger(&self) {
        self.aborted.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
        if let Some(kill) = self.kill.lock().unwrap().take() {
            kill();
        }
    }

    async fn wait(&self) {
        loop {
            let notified = self.notify.notified();
            if self.is_set() {
                return;
            }
            notified.await;
        }
    }

    /// Races work that is safe to drop half-way (connecting, reading the pipe, uploading parts,
    /// waiting on the producer) against Ctrl-C. Never used for a send: a message whose id never
    /// came back would be left in the chat with nothing naming it.
    async fn race<T>(&self, work: impl Future<Output = Result<T>>) -> Result<T> {
        tokio::select! {
            result = work => result,
            _ = self.wait() => Err(Interrupted.into()),
        }
    }
}

/// How an error is worded inside the rollback report.
fn message_of(err: &anyhow::Error) -> String {
    if err.downcast_ref::<Interrupted>().is_some() {
        "Stopped before the backup was finished.".into()
    } else {
        err.to_string()
    }
}

pub async fn run_stream_upload(
    name: &str,
    child_argv: &[String],
    options: &Options,
    _shortcut: Option<&str>,
    deps: &Deps,
) -> Result<()> {
    // The `From` line below prints the argv, which is how a tarc shortcut shows its long form.
    run_stream_upload_with(name, child_argv, options, deps, &StreamOptions::default())
        .await
        .map(|_| ())
}

pub async fn run_stream_upload_with(
    name: &str,
    child_argv: &[String],
    options: &Options,
    deps: &Deps,
    hooks: &StreamOptions,
) -> Result<StreamUploaded> {
    let config_dir = &deps.config_dir;

    // Before the command starts: a note Telegram would refuse must not wait for an hour of
    // pg_dump to be found out.
    let note = parse_note(options.note.as_deref())?;

    let config = load_config(config_dir)?;
    let settings = resolve_settings(
        &options.overrides(),
        &config,
        &display(&config_file(config_dir)),
    )?;
    let chat = require_chat(&settings)?;
    let chunk_size = settings.chunk_size;
    let concurrency = settings.upload_concurrency;

    // Before the record, the connection and the command. No check value is kept: a stream is
    // never resumed, so there is no second run to compare with.
    let mut keys: Option<Keys> = None;
    let mut enc: Option<Map<String, Value>> = None;
    if options.encrypt {
        let chosen = (deps.ask_new_password)()?;
        let salt = new_salt();
        keys = Some(derive_keys(&chosen.password, &salt)?);
        let mut map = Map::new();
        map.insert("salt".into(), Value::from(salt));
        if let Some(hint) = chosen.hint.as_deref().filter(|h| !h.is_empty()) {
            map.insert("hint".into(), Value::from(hint));
        }
        enc = Some(map);
    }

    let id = new_backup_id();
    let key = stream_key(&id);

    // The record exists to say what is already in the chat if the run dies; `kind` tells status
    // and delete there is nothing to resume.
    let mut state = Record::new();
    state.insert("v".into(), Value::from(1));
    state.insert("kind".into(), Value::from("stream"));
    state.insert("id".into(), Value::from(id.clone()));
    state.insert("chat".into(), Value::from(chat.clone()));
    state.insert("name".into(), Value::from(name));
    state.insert("chunkSize".into(), Value::from(chunk_size));
    state.insert("done".into(), Value::Object(Map::new()));
    save_state(&key, &state, config_dir)?;

    for gone in prune_states(config_dir, MAX_STATES)? {
        let field = |k: &str| {
            gone.get(k)
                .map(crate::js::value_string)
                .unwrap_or_else(|| "undefined".into())
        };
        deps.err(&format!(
            "\nDropped the record of unfinished backup {}: telstore keeps the {MAX_STATES} most recent. The chunks it \
             sent are still in {}, searchable by that id, but that backup can no longer be resumed.\n",
            field("id"),
            field("chat")
        ));
    }

    crate::interrupt::set_backup_id(&id);

    // Handed out before connecting: from the moment the record exists a Ctrl-C has something to
    // unwind, and exiting on the spot would leave exactly the chunks this command promises not to.
    let stop = Arc::new(Stop::default());
    {
        let stop = stop.clone();
        (hooks.on_abortable)(Arc::new(move || stop.trigger()), chat.clone());
    }

    let retry = deps.retry.with_on_retry(on_retry_for(deps));

    deps.log(&format!("Backup {id}"));
    deps.log(&format!(
        "Name   {name} (chunks of {})",
        format_bytes(chunk_size as f64)
    ));
    if let Some(enc) = &enc {
        deps.log(&format!("Lock   encrypted{}", hint_suffix(enc)));
    }
    deps.log(&format!("From   {}", child_argv.join(" ")));
    deps.log(&format!("To     {}\n", describe_chat(&chat)));

    // Every message id this run put in the chat, in order. The record is the durable copy; this
    // one is right even when writing the record is what failed.
    let mut sent: Vec<i32> = Vec::new();
    let mut client: Option<Client> = None;

    let result = async {
        let connected = stop.race(deps.connect(&config, settings.verbose)).await?;
        client = Some(connected.clone());
        let client = connected;

        // Starting someone's command after they asked telstore to stop is what this refuses.
        if stop.is_set() {
            return Err(Interrupted.into());
        }

        let tmp = temp_dir_for(config_dir);
        std::fs::create_dir_all(&tmp)?;

        let mut child = spawn_command(child_argv, Pipe::Stdout)?;
        *stop.kill.lock().unwrap() = Some(Box::new(child.killer()));
        if stop.is_set() {
            child.kill();
        }
        let stdout = child.stdout.take().ok_or_else(|| anyhow!("The command has no output to read."))?;
        let mut reader = ChunkReader::new(stdout);

        let mut size = 0u64;
        let mut count = 0u64;
        let mut progress: Option<Progress> = None;

        let outcome = async {
            let read = async {
                loop {
                    let file = tmp.join(format!("{id}-{count}.chunk"));

                    // Named before the open, so a second Ctrl-C during it still finds the file.
                    crate::interrupt::set_temp_chunk(Some(file.clone()));

                    let handle = std::fs::OpenOptions::new()
                        .create(true)
                        .truncate(true)
                        .read(true)
                        .write(true)
                        .open(&file)?;

                    let step = async {
                        // Nothing pulls ahead of this: the backlog waits in the pipe and the
                        // child, not in this process's memory.
                        let filled = stop.race(reader.fill(&handle, chunk_size)).await?;

                        // An abort that landed during the fill must not become one more chunk.
                        if stop.is_set() {
                            return Err(Interrupted.into());
                        }

                        if filled.bytes > 0 {
                            // Asked of bytes that arrived: a stream ending exactly on a boundary
                            // reports eof only on the fill after it.
                            if count >= hooks.max_chunks {
                                bail!(
                                    "This command has already produced {} chunks of {} and has not finished, which \
                                     is as many as a backup holds. Run again with a larger --chunk-size.",
                                    hooks.max_chunks,
                                    format_bytes(chunk_size as f64)
                                );
                            }

                            let file_name = chunk_file_name(&id, count);

                            // No bar until there is something to draw one for.
                            let label = format!("Chunk {}", count + 1);
                            let bar = match &progress {
                                None => {
                                    let bar = Progress::stream(&label, deps.write_err.clone());
                                    progress = Some(bar.clone());
                                    bar
                                }
                                Some(bar) => {
                                    bar.set_label(&label);
                                    bar.clone()
                                }
                            };

                            // A fresh iv per chunk, never derived from the index.
                            let iv = keys.as_ref().map(|_| new_iv());
                            let mut range = RangeOptions::new(0, filled.bytes, file_name.clone());
                            range.concurrency = concurrency;
                            range.part_size = deps.part_size;
                            range.retry = retry.clone();
                            range.on_progress = Some(Arc::new(move |n| bar.advance(n)));
                            let mut plain = None;
                            if let (Some(keys), Some(iv)) = (&keys, &iv) {
                                let (transform, hasher) = encrypting(ChunkCipher::new(&keys.chunk_key, iv)?);
                                range.transform = Some(transform);
                                plain = Some(hasher);
                            }

                            let uploaded = stop.race(upload_range(&*client, &handle, range)).await?;

                            // A stream knows the number, not the count; the card carries the total.
                            let message_id = send_chunk(
                                &*client,
                                &chat,
                                &uploaded.input_file,
                                &file_name,
                                &chunk_caption(&id, count + 1, None),
                            )
                            .await?;

                            // Before the record: a record write that fails must not hide this
                            // message from the rollback.
                            sent.push(message_id);

                            let mut entry = Record::new();
                            entry.insert("msgId".into(), Value::from(message_id));
                            entry.insert("size".into(), Value::from(filled.bytes));
                            entry.insert("sha256".into(), Value::from(uploaded.sha256));
                            if let (Some(iv), Some(plain)) = (iv, plain) {
                                entry.insert("iv".into(), Value::from(iv));
                                entry.insert("plainSha256".into(), Value::from(finish_hash(&plain)));
                            }
                            mark_chunk_done(&key, &mut state, count, entry, config_dir)?;

                            size += filled.bytes;
                            count += 1;
                        }
                        Ok::<_, anyhow::Error>(filled.eof)
                    }
                    .await;

                    drop(handle);
                    discard_chunk_file(&file, &|text| deps.err(text), chunk_size);
                    // Unsaid whether the removal worked: if it did not, it has been named already.
                    crate::interrupt::set_temp_chunk(None);

                    if step? {
                        return Ok::<_, anyhow::Error>(());
                    }
                }
            }
            .await;

            // A send that fails must not leave "Error: ..." printed over the bar's own line.
            if let Some(bar) = &progress {
                bar.finish();
            }
            read?;

            // An EOF after a crash and an EOF after success are the same event on this end of the
            // pipe; only the exit code tells them apart.
            let exit = stop.race(child.exited()).await?;

            if let Some(signal) = &exit.signal {
                bail!(
                    "{} was killed by {signal} after writing {}. telstore is not sending the manifest: what it wrote is \
                     an unfinished file.",
                    child_argv[0],
                    format_bytes(size as f64)
                );
            }
            if exit.code != Some(0) {
                bail!(
                    "{} exited {} after writing {}. telstore is not sending the manifest: what it wrote is an \
                     unfinished file.",
                    child_argv[0],
                    exit.code.map(|c| c.to_string()).unwrap_or_else(|| "null".into()),
                    format_bytes(size as f64)
                );
            }

            // A clean exit having written nothing is usually wrong arguments, and a backup of
            // nothing restores nothing.
            if size == 0 {
                bail!("{} wrote nothing, so there is no backup to make.", child_argv[0]);
            }

            let mut manifest = manifest_from_record(
                NewManifest {
                    id: &id,
                    name,
                    size,
                    chunk_size,
                    created_at: iso_string(now_ms()),
                    note: note.as_deref(),
                    enc: enc.as_ref().map(manifest_enc),
                    chunks: Vec::new(),
                },
                &state,
                count,
            );

            if let Some(keys) = &keys {
                let hashes: Vec<String> = (0..count)
                    .map(|i| {
                        state["done"][i.to_string()]["plainSha256"].as_str().unwrap_or_default().to_string()
                    })
                    .collect();
                manifest = seal_manifest(&manifest, keys, &hashes);
            }

            let card = send_manifest(
                &*client,
                &chat,
                &serialize_manifest(&manifest),
                &manifest_file_name(&id),
                &card_caption(&manifest, keys.is_some()),
            )
            .await?;

            // Pushed last so a rollback removes it last: the manifest is the only index of the
            // ids under it. Into the record too, before anything can leave that record behind.
            sent.push(card);
            state.insert("manifestMsgId".into(), Value::from(card));
            save_state(&key, &state, config_dir)?;

            deps.log(&format!("\nDone. Restore with:\n  telstore restore {id}"));

            // Cleared after the closing line, so the record still protects a run that fails
            // writing it.
            clear_state(&key, config_dir)?;

            Ok::<_, anyhow::Error>(StreamUploaded { id: id.clone(), chunks: count, size })
        }
        .await;

        // A run that fell over mid-chunk leaves the producer blocked on a pipe nobody reads:
        // kill it and let go of the pipe, which turns that wait into an EPIPE it can act on.
        if outcome.is_err() {
            child.kill();
            reader.close();
        }
        outcome
    }
    .await;

    let result = match result {
        Ok(done) => Ok(done),
        // Whatever an abort surfaced as, the reason the run stopped is the Ctrl-C.
        Err(err) => {
            let err = if stop.is_set() {
                Interrupted.into()
            } else {
                err
            };
            Err(rollback(err, &sent, client.as_ref(), &chat, &id, &key, deps, &retry).await)
        }
    };

    // A connect that failed leaves nothing to close.
    if let Some(client) = &client {
        close_quietly(&**client).await;
    }

    result
}

/// A chunk left by a failed stream is one nothing will ever point at, so removing them is part
/// of failing. Returns the error to end with: the original once the chat is clean, or a report
/// of the rollback that could not finish.
#[allow(clippy::too_many_arguments)]
async fn rollback(
    err: anyhow::Error,
    sent: &[i32],
    client: Option<&Client>,
    chat: &str,
    id: &str,
    key: &str,
    deps: &Deps,
    retry: &crate::retry::RetryOptions,
) -> anyhow::Error {
    let config_dir = &deps.config_dir;
    let client = match client {
        Some(client) if !sent.is_empty() => client,
        _ => {
            // Cleared even when it names nothing: an empty record still counts against MAX_STATES.
            if let Err(clear) = clear_state(key, config_dir) {
                return clear;
            }
            return err;
        }
    };

    // "message" rather than "chunk": the manifest may be on this list.
    deps.err(&format!(
        "\nRemoving the {} this run already sent...\n",
        plural(sent.len() as u64, "message")
    ));

    let loud = sent.len() > MESSAGE_BATCH_SIZE;
    let removed = AtomicUsize::new(0);
    let on_batch = |done: usize, total: usize| {
        removed.store(done, Ordering::SeqCst);
        if loud {
            deps.err(&format!("\rRemoving messages {done}/{total}…"));
        }
    };

    if let Err(cleanup) = delete_messages(
        &**client,
        chat,
        sent,
        retry,
        MESSAGE_BATCH_SIZE,
        Some(&on_batch),
    )
    .await
    {
        // The record stays: with no manifest in the chat it is the only list of these ids, and
        // `delete` reads it. The chat is always named, since a later `delete` would otherwise
        // resolve its own destination and fire these ids at that one.
        return anyhow!(
            "{}\n\ntelstore then removed {} of the {} it had sent before Telegram refused: {cleanup}. The rest are \
             still in {}. The local record was left in place on purpose — it is the only list of them on this \
             machine. Run \"{}\" to remove them.",
            message_of(&err),
            removed.load(Ordering::SeqCst),
            plural(sent.len() as u64, "message"),
            chat_name(chat),
            delete_command(id, Some(chat))
        );
    }

    if loud {
        deps.err("\n");
    }

    if let Err(clear) = clear_state(key, config_dir) {
        return clear;
    }

    err
}
