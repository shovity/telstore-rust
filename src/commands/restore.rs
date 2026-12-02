//! `telstore restore <id>...`: each backup downloaded chunk by chunk into `<target>.partial`,
//! every chunk proven against the manifest, then renamed into place.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Result, bail};
use serde_json::json;

use crate::cipher::{ChunkCipher, Opened, decrypt_in_place};
use crate::cli::Options;
use crate::commands::{Batch, Deps, Line};
use crate::config::{config_file, display, load_config};
use crate::downloader::{DownloadOptions, download_to_file};
use crate::fsio::hash_range;
use crate::interrupt;
use crate::js::{len16, pad_end};
use crate::manifest::{Manifest, ManifestChunk, parse_manifest, safe_out_name};
use crate::password::{UnlockOptions, unlock_manifest};
use crate::progress::{Progress, bytes, format_duration};
use crate::retry::OnRetry;
use crate::session::assert_logged_in;
use crate::settings::{Settings, require_chat, resolve_settings};
use crate::state::{
    MAX_RESTORES, clear_restore, prune_restores, resolve_path, restore_key, save_restore,
};
use crate::text::Finished;
use crate::tg::{Client, close_quietly, find_manifest_message, get_message, read_message_bytes};

/// Past a minute of waiting the pause needs saying; below that it is shorter than the time a
/// user would spend wondering about it.
const LONG_WAIT_MS: u64 = 60_000;

/// A transient error that clears on the next try is not news; by the third retry it has
/// outlived two backoffs and is worth a line.
const ANNOUNCE_AFTER_ATTEMPT: u32 = 3;

/// Shared with the streaming restore. A retry nobody is told about looks exactly like a hung
/// transfer, because the bar simply stops moving while the wait runs.
pub fn create_on_retry(warn: Line) -> OnRetry {
    Arc::new(
        move |err: &anyhow::Error, attempt: u32, delay_ms: u64, elapsed_ms: u64| {
            if delay_ms > LONG_WAIT_MS {
                warn(&format!(
                    "\nTelegram wants {} of waiting before the next part ({err}). telstore is waiting and will carry on \
                 by itself, leave it running.\n",
                    format_duration(delay_ms as f64 / 1000.0)
                ));
                return;
            }

            // An attempt that took a minute to fail spent that minute with the bar frozen, which is
            // what a hang looks like: worth a line whatever the attempt number.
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

pub(crate) fn load_settings(
    deps: &Deps,
    options: &Options,
) -> Result<(crate::config::Config, Settings)> {
    let config = load_config(&deps.config_dir)?;
    let settings = resolve_settings(
        &options.overrides(),
        &config,
        &display(&config_file(&deps.config_dir)),
    )?;
    Ok((config, settings))
}

/// What a single restore wrote.
#[derive(Debug)]
pub struct Restored {
    pub path: PathBuf,
    pub size: u64,
}

/// How many chunks at the front of a .partial already hold what the manifest says. The
/// evidence is the file, never a record: a record is a claim anyone can edit between runs.
/// Downloads run in order, so what is present is a prefix and the first mismatch ends the scan.
fn scan_partial(
    file: &File,
    manifest: &Manifest,
    deps: &Deps,
    expected: &dyn Fn(&ManifestChunk) -> Option<String>,
) -> Result<usize> {
    let mut done = 0;

    for chunk in &manifest.chunks {
        let digest = hash_range(file, chunk.i * manifest.chunk_size, chunk.size)?;

        if expected(chunk).as_deref() != Some(digest.as_str()) {
            break;
        }

        done += 1;
        deps.log(&format!(
            "Chunk {}/{} already restored, skipping.",
            chunk.i + 1,
            manifest.chunks.len()
        ));
    }

    Ok(done)
}

fn is_not_found(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::NotFound
}

/// Only NotFound means "no file yet": a permission error read as absence would have telstore
/// overwrite the user's file without asking.
pub(crate) fn exists(target: &Path) -> Result<bool> {
    match std::fs::metadata(target) {
        Ok(_) => Ok(true),
        Err(err) if is_not_found(&err) => Ok(false),
        Err(err) => Err(err.into()),
    }
}

/// One backup. `shared` is the connection: opened here when there is none yet, so a batch
/// connects once and a single restore connects after its own checks, as the original did.
async fn restore_one(
    backup_id: &str,
    options: &Options,
    cwd: &Path,
    deps: &Deps,
    shared: &mut Option<Client>,
    known: &mut Vec<String>,
) -> Result<Restored> {
    let (config, settings) = load_settings(deps, options)?;
    let chat = require_chat(&settings)?;
    let warn = deps.write_err.clone();
    let on_retry = create_on_retry(warn.clone());

    let client = match shared {
        Some(client) => client.clone(),
        None => {
            let client = deps.connect(&config, settings.verbose).await?;
            *shared = Some(client.clone());
            client
        }
    };

    let Some(manifest_message) = find_manifest_message(&*client, &chat, backup_id).await? else {
        bail!(
            "No manifest found for {backup_id} in {chat}. Check the backup id, or use --chat to point at the right chat."
        );
    };

    let manifest = parse_manifest(&read_message_bytes(&*client, &manifest_message).await?)?;

    // Before the overwrite question and the .partial: a password that cannot be had must cost
    // nothing, and nobody should answer [y/N] about a file telstore then cannot write.
    let opened: Option<Opened> = if manifest.is_encrypted() {
        let say = |line: &str| deps.log(line);
        let unlock = UnlockOptions {
            ask: &*deps.read_secret,
            interactive: deps.interactive,
            say: &say,
        };
        Some(unlock_manifest(&manifest, &unlock, known)?.opened)
    } else {
        None
    };

    // What a finished chunk hashes to in the .partial: decrypted chunks are plaintext there,
    // and only the sealed hash says what that plaintext must be.
    let on_disk = |chunk: &ManifestChunk| -> Option<String> {
        match &opened {
            Some(opened) => opened.plain_sha256.get(chunk.i as usize).cloned(),
            None => chunk.sha256.as_str().map(str::to_string),
        }
    };

    let target = match &options.out {
        Some(out) => resolve_path(cwd, Path::new(out)),
        None => resolve_path(cwd, Path::new(&safe_out_name(manifest.name_value())?)),
    };
    let target_text = target.to_string_lossy().into_owned();
    let partial = PathBuf::from(format!("{target_text}.partial"));
    let partial_text = partial.to_string_lossy().into_owned();
    let count = manifest.chunks.len();

    let key = restore_key(backup_id, &target_text);

    // The record is a signpost for `status`, never evidence, so one that cannot be written
    // warns once and gets out of the way — once, not per chunk, so it does not tear the bar.
    let record_warned = AtomicBool::new(false);
    let note = |done: usize| {
        let record = json!({
            "v": 1,
            "id": backup_id,
            "target": target_text,
            "chat": chat,
            "size": manifest.size,
            "chunks": count,
            "done": done,
        });
        if let Err(err) = save_restore(&key, &record, &deps.config_dir) {
            if record_warned.swap(true, Ordering::SeqCst) {
                return;
            }
            warn(&format!(
                "\nWarning: could not record restore progress: {err}\n"
            ));
        }
    };

    if exists(&target)?
        && !(deps.confirm)(&format!("{target_text} already exists. Overwrite? [y/N] "))?
    {
        bail!("Cancelled on request.");
    }

    deps.log(&format!("Backup {}", manifest.id()));
    if opened.is_some() {
        deps.log("Lock   encrypted");
    }
    deps.log(&format!(
        "File   {target_text} ({}, {count} chunks)\n",
        bytes(manifest.size)
    ));

    // Read-write keeps what an earlier run left behind. Only NotFound means "no file yet": a
    // permission error quietly becoming "start over" is how hours of downloading disappear.
    let (mut file, resuming) = match OpenOptions::new().read(true).write(true).open(&partial) {
        Ok(file) => (file, true),
        Err(err) if is_not_found(&err) => {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&partial)?;
            (file, false)
        }
        Err(err) => return Err(err.into()),
    };

    // Only now is there a .partial for Ctrl-C to say a later run can carry on from.
    interrupt::set_backup_id(backup_id);

    {
        // Extends a short .partial with zeros and cuts a long one, touching no byte below the
        // size — one path for a fresh file and a resumed one.
        file.set_len(manifest.size)?;

        let mut done = 0;

        if resuming {
            // A large scan runs for minutes; the heading lands first and a line per chunk follows.
            deps.log(&format!("Checking what is already in {partial_text}..."));
            done = scan_partial(&file, &manifest, deps, &on_disk)?;
            if done == 0 {
                deps.log(&format!(
                    "Nothing in {partial_text} matches this backup, starting over."
                ));
            }
            deps.log("");
        }

        note(done);

        // Signposts only: dropping one costs a line of `status` for a .partial that still resumes.
        if let Err(err) = prune_restores(&deps.config_dir, MAX_RESTORES) {
            warn(&format!(
                "\nWarning: could not tidy old restore records: {err}\n"
            ));
        }

        let pending = &manifest.chunks[done..];

        // A .partial already holding every chunk gets no bar at all.
        if let Some(first) = pending.first() {
            let present: u64 = manifest.chunks[..done].iter().map(|c| c.size).sum();

            // One bar for the whole file; chunks an earlier run left count towards it but not
            // towards the speed.
            let progress = Progress::new(
                manifest.size,
                present,
                &format!("Chunk {}/{count}", first.i + 1),
                warn.clone(),
            );

            let result: Result<()> = async {
                for chunk in pending {
                    progress.set_label(&format!("Chunk {}/{count}", chunk.i + 1));

                    let message = match chunk.msg_id() {
                        Some(id) => get_message(&*client, &chat, id).await?,
                        None => None,
                    };

                    let Some(message) = message else {
                        bail!(
                            "Missing chunk {}/{count}: message {} is no longer in {chat}. This backup cannot be restored.",
                            chunk.i + 1,
                            chunk.msg_id_text()
                        );
                    };

                    let advance = progress.clone();
                    let downloaded = download_to_file(
                        &*client,
                        &message,
                        &file,
                        DownloadOptions {
                            offset: chunk.i * manifest.chunk_size,
                            on_progress: Some(Arc::new(move |n| advance.advance(n))),
                            retry: deps.retry.with_on_retry(on_retry.clone()),
                            concurrency: settings.download_concurrency,
                        },
                    )
                    .await?;

                    if downloaded.size != chunk.size {
                        bail!(
                            "Chunk {} has {} bytes, the manifest records {} bytes — mismatch.",
                            chunk.i + 1,
                            downloaded.size,
                            chunk.size
                        );
                    }

                    if !chunk.sha256_matches(&downloaded.sha256) {
                        bail!(
                            "Chunk {} has a sha256 that does not match the manifest. The download is kept at \
                             {partial_text} for inspection.",
                            chunk.i + 1
                        );
                    }

                    // Only after the ciphertext matched: that proves these are the bytes that went
                    // up, and the seal proves the plaintext hash checked next.
                    if let Some(opened) = &opened {
                        let cipher = ChunkCipher::new(&opened.keys.chunk_key, chunk.iv.as_deref().unwrap_or_default())?;
                        let clear = decrypt_in_place(&mut file, chunk.i * manifest.chunk_size, chunk.size, &cipher)?;

                        if opened.plain_sha256.get(chunk.i as usize) != Some(&clear) {
                            bail!(
                                "Chunk {} matched its encrypted sha256 but decrypted to bytes that do not match the \
                                 manifest. That points at telstore rather than at the backup; nothing was renamed, \
                                 and the download is kept at {partial_text} for inspection.",
                                chunk.i + 1
                            );
                        }
                    }

                    note(chunk.i as usize + 1);
                }
                Ok(())
            }
            .await;

            // Closed whether or not the loop failed, so "Error: ..." never lands on the bar.
            progress.finish();
            result?;
        }
    }
    drop(file);

    // Last line of defence: every chunk matched and the file is still the wrong length means
    // the layout went wrong; better to fail than rename a wrong file into the real one.
    let written = std::fs::metadata(&partial)?.len();
    if written != manifest.size {
        bail!(
            "The assembled file has {written} bytes, the manifest records {} bytes — mismatch. The download is kept \
             at {partial_text} for inspection.",
            manifest.size
        );
    }

    std::fs::rename(&partial, &target)?;

    if let Err(err) = clear_restore(&key, &deps.config_dir) {
        warn(&format!(
            "\nWarning: could not remove the restore record: {err}\n"
        ));
    }

    deps.log(&format!(
        "\nDone. Wrote {} to {target_text}",
        bytes(manifest.size)
    ));

    Ok(Restored {
        path: target,
        size: manifest.size,
    })
}

/// One backup on a connection of its own, closed on the way out whatever happened.
pub async fn run_restore(
    backup_id: &str,
    options: &Options,
    cwd: &Path,
    deps: &Deps,
) -> Result<Restored> {
    let mut shared = None;
    let mut known = Vec::new();
    let result = restore_one(backup_id, options, cwd, deps, &mut shared, &mut known).await;
    if let Some(client) = shared {
        close_quietly(&*client).await;
    }
    result
}

pub async fn run_restores(ids: &[String], options: &Options, deps: &Deps) -> Result<Batch> {
    let cwd = std::env::current_dir()?;
    run_restores_in(ids, options, &cwd, deps).await
}

/// `restore a b c` is three restores, each with its own manifest, name and verification, over
/// one login and one connection.
pub async fn run_restores_in(
    ids: &[String],
    options: &Options,
    cwd: &Path,
    deps: &Deps,
) -> Result<Batch> {
    // One id reads exactly as it did before batches: --out works and the error reaches the caller.
    if ids.len() == 1 {
        run_restore(&ids[0], options, cwd, deps).await?;
        return Ok(Batch { failed: 0 });
    }

    // Everything visible on the command line is settled before the first byte arrives.
    if options.out.is_some() {
        bail!(
            "--out names one file, and this run restores {} backups. Leave it off to write each one under the name in \
             its own manifest, or restore them one command at a time to choose the names yourself.",
            ids.len()
        );
    }

    if let Some(duplicate) = ids
        .iter()
        .enumerate()
        .find(|(index, id)| ids.iter().position(|x| x == *id) != Some(*index))
    {
        bail!(
            "{} is named twice. Restoring one backup twice would write the same file over itself — name it once.",
            duplicate.1
        );
    }

    let (config, settings) = load_settings(deps, options)?;

    // Once for the batch, not once per id as though each backup were the problem.
    assert_logged_in(&config)?;
    require_chat(&settings)?;

    let warn = deps.write_err.clone();
    let mut shared: Option<Client> = None;
    // A password that opened one backup is tried silently on the rest before asking again.
    let mut known: Vec<String> = Vec::new();
    let mut results: Vec<(String, Result<Restored, String>)> = Vec::new();

    for (index, backup_id) in ids.iter().enumerate() {
        if index > 0 {
            deps.log("");
        }
        deps.log(&format!("[{}/{}] {backup_id}", index + 1, ids.len()));

        match restore_one(backup_id, options, cwd, deps, &mut shared, &mut known).await {
            Ok(restored) => {
                interrupt::push_finished(Finished {
                    path: restored.path.to_string_lossy().into_owned(),
                    id: backup_id.clone(),
                });
                results.push((backup_id.clone(), Ok(restored)));
            }
            Err(err) => {
                // Named now, not only in a summary that arrives an hour later.
                let message = err.to_string();
                warn(&format!("\n{backup_id} failed: {message}\n"));
                results.push((backup_id.clone(), Err(message)));
            }
        }

        // Cleared whatever happened: Ctrl-C while the next id connects must not name this one.
        interrupt::clear_backup_id();
    }

    if let Some(client) = shared {
        close_quietly(&*client).await;
    }

    let failed = results.iter().filter(|(_, r)| r.is_err()).count();

    deps.log("");
    for line in summary_lines(&results, failed) {
        deps.log(&line);
    }

    Ok(Batch { failed })
}

/// Every id gets a line, worked or not: one missing would be a backup nobody could tell the fate of.
fn summary_lines(results: &[(String, Result<Restored, String>)], failed: usize) -> Vec<String> {
    let width = results.iter().map(|(id, _)| len16(id)).max().unwrap_or(0);
    let restored = results.len() - failed;

    let mut lines = vec![
        format!(
            "{} backups: {restored} restored, {failed} failed.",
            results.len()
        ),
        String::new(),
    ];
    for (id, result) in results {
        let id = pad_end(id, width);
        lines.push(match result {
            Err(error) => format!("  {id}  failed: {error}"),
            Ok(r) => format!("  {id}  {} ({})", r.path.to_string_lossy(), bytes(r.size)),
        });
    }
    lines
}
