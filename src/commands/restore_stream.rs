//! `telstore restore <id> -- tar xzf -`: the backup's bytes go to a command's stdin instead of
//! into a file. No .partial, no resume, no rename: what replaces them is the order of two things
//! — verify the chunk, then hand it over — and the command's exit status.

use std::fs::OpenOptions;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Result, bail};
use tokio::process::ChildStdin;

use crate::cipher::{ChunkCipher, Opened, decrypt_in_place};
use crate::cli::Options;
use crate::commands::Deps;
use crate::commands::restore::create_on_retry;
use crate::config::{config_file, display, load_config};
use crate::downloader::{DownloadOptions, download_to_file};
use crate::interrupt;
use crate::manifest::parse_manifest;
use crate::password::{UnlockOptions, unlock_manifest};
use crate::progress::{Progress, bytes, format_bytes, plural};
use crate::retry::OnRetry;
use crate::session::assert_logged_in;
use crate::settings::{Settings, require_chat, resolve_settings};
use crate::state::temp_dir_for;
use crate::stream::{
    DestinationGone, Exit, Pipe, Spawned, discard_chunk_file, spawn_command, write_chunk_to,
};
use crate::text::{describe_chat, is_gzip_name, shell_arg};
use crate::tg::{Client, close_quietly, find_manifest_message, get_message, read_message_bytes};

/// How long a write that found the pipe gone waits for the command's exit status, so the
/// message can name it. The original learned it from a race the exit nearly always won.
const EXIT_GRACE: Duration = Duration::from_millis(100);

/// What the run leaves for the cleanup that follows it, whichever way it ended.
struct Run {
    child: Option<Spawned>,
    stdin: Option<ChildStdin>,
    ended: bool,
}

pub async fn run_restore_stream(
    id: &str,
    child_argv: &[String],
    options: &Options,
    require_gzip_name: bool,
    deps: &Deps,
) -> Result<()> {
    let config = load_config(&deps.config_dir)?;
    assert_logged_in(&config)?;
    let settings = resolve_settings(
        &options.overrides(),
        &config,
        &display(&config_file(&deps.config_dir)),
    )?;
    let chat = require_chat(&settings)?;
    let on_retry = create_on_retry(deps.write_err.clone());

    interrupt::set_backup_id(id);

    let client = deps.connect(&config, settings.verbose).await?;
    let mut run = Run {
        child: None,
        stdin: None,
        ended: false,
    };

    let result = stream(
        &mut run,
        &client,
        id,
        child_argv,
        &chat,
        &settings,
        on_retry,
        require_gzip_name,
        deps,
    )
    .await;

    // A run that fell over mid-chunk leaves the command blocked on a pipe nothing will write to
    // again: closing the pipe turns that wait into something it can act on, and the kill is for
    // a command that is not waiting on stdin at all.
    if let Some(child) = &run.child
        && !run.ended
    {
        drop(run.stdin.take());
        child.kill();
    }

    interrupt::set_child_killer(None);
    close_quietly(&*client).await;

    result
}

#[allow(clippy::too_many_arguments)]
async fn stream(
    run: &mut Run,
    client: &Client,
    id: &str,
    argv: &[String],
    chat: &str,
    settings: &Settings,
    on_retry: OnRetry,
    require_gzip_name: bool,
    deps: &Deps,
) -> Result<()> {
    let name = argv.first().map(String::as_str).unwrap_or_default();
    let written = Arc::new(AtomicU64::new(0));

    let Some(manifest_message) = find_manifest_message(&**client, chat, id).await? else {
        bail!(
            "No manifest found for {id} in {chat}. Check the backup id, or use --chat to point at the right chat."
        );
    };

    // parse_manifest already checks the whole-backup arithmetic; it is not repeated here.
    let manifest = parse_manifest(&read_message_bytes(&**client, &manifest_message).await?)?;
    let count = manifest.chunks.len();

    // Before the download: tar would find out too, but only after every byte had arrived.
    if require_gzip_name && !is_gzip_name(&manifest.name()) {
        bail!(
            "{id} is called {}, which does not claim to be gzipped, and tarx always extracts with \"tar xzf -\". Run \
             \"telstore restore {} -- tar xf -\" if it is a plain tar archive. Refused now rather than after the \
             whole backup has been downloaded, which is when tar would find out.",
            manifest.name(),
            shell_arg(id)
        );
    }

    // Before the command starts: a restore that cannot be decrypted should cost nothing.
    let opened: Option<Opened> = if manifest.is_encrypted() {
        let say = |line: &str| deps.log(line);
        let unlock = UnlockOptions {
            ask: &*deps.read_secret,
            interactive: deps.interactive,
            say: &say,
        };
        Some(unlock_manifest(&manifest, &unlock, &mut Vec::new())?.opened)
    } else {
        None
    };

    deps.log(&format!("Backup {id}"));
    deps.log(&format!(
        "Name   {} ({}, {})",
        manifest.name(),
        plural(count as u64, "chunk"),
        bytes(manifest.size)
    ));
    if opened.is_some() {
        deps.log("Lock   encrypted");
    }
    deps.log(&format!("From   {}", describe_chat(chat)));
    deps.log(&format!("Into   {}\n", argv.join(" ")));

    let tmp = temp_dir_for(&deps.config_dir);
    std::fs::create_dir_all(&tmp)?;

    // Before the first download: a command that cannot start costs nothing here.
    let mut spawned = spawn_command(argv, Pipe::Stdin)?;
    interrupt::set_child_killer(Some(Box::new(spawned.killer())));
    run.stdin = spawned.stdin.take();
    run.child = Some(spawned);

    let child = run.child.as_ref().expect("spawned");
    let Some(stdin) = run.stdin.as_mut() else {
        bail!("Cannot write into {name}: it has no stdin.")
    };

    // Bytes counted as they go into the pipe, so the final comparison is a measurement rather
    // than a restatement of what the manifest expected.
    let handed = {
        let written = written.clone();
        move |n: u64| {
            written.fetch_add(n, Ordering::SeqCst);
        }
    };

    let progress = Progress::new(
        manifest.size,
        0,
        &format!("Chunk 1/{count}"),
        deps.write_err.clone(),
    );

    let looped: Result<()> = async {
        for chunk in &manifest.chunks {
            let file_path = tmp.join(format!("{id}-{}.chunk", chunk.i));

            // Said before the open: the handler must hold the name while the file can exist.
            interrupt::set_temp_chunk(Some(file_path.clone()));

            let outcome: Result<()> = async {
                let mut file =
                    OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&file_path)?;

                progress.set_label(&format!("Chunk {}/{count}", chunk.i + 1));

                // Every network step is raced against the command's exit: a command that died two
                // minutes into a long download leaves that download with nowhere to go.
                let fetched = async {
                    match chunk.msg_id() {
                        Some(msg_id) => get_message(&**client, chat, msg_id).await,
                        None => Ok(None),
                    }
                };
                let message = tokio::select! {
                    biased;
                    result = fetched => result.map_err(|err| network_failed(&err, name, load(&written)))?,
                    err = gone(child, name, &written, manifest.size) => return Err(err),
                };

                let Some(message) = message else {
                    bail!(
                        "Missing chunk {}/{count}: message {} is no longer in {chat}. This backup cannot be restored. {}",
                        chunk.i + 1,
                        chunk.msg_id_text(),
                        received(name, load(&written))
                    );
                };

                let advance = progress.clone();
                let download = download_to_file(
                    &**client,
                    &message,
                    &file,
                    DownloadOptions {
                        offset: 0,
                        on_progress: Some(Arc::new(move |n| advance.advance(n))),
                        retry: deps.retry.with_on_retry(on_retry.clone()),
                        concurrency: settings.download_concurrency,
                    },
                );
                let downloaded = tokio::select! {
                    biased;
                    result = download => result.map_err(|err| network_failed(&err, name, load(&written)))?,
                    err = gone(child, name, &written, manifest.size) => return Err(err),
                };

                if downloaded.size != chunk.size {
                    bail!(
                        "Chunk {} arrived with {} bytes and the manifest records {} — mismatch. {}",
                        chunk.i + 1,
                        downloaded.size,
                        chunk.size,
                        received(name, load(&written))
                    );
                }

                if !chunk.sha256_matches(&downloaded.sha256) {
                    bail!(
                        "Chunk {} has a sha256 that does not match the manifest. {}",
                        chunk.i + 1,
                        received(name, load(&written))
                    );
                }

                // No byte reaches the command before its chunk is verified — as plaintext, for an
                // encrypted backup: decrypted here, hashed against the seal, only then pumped.
                if let Some(opened) = &opened {
                    let cipher = ChunkCipher::new(&opened.keys.chunk_key, chunk.iv.as_deref().unwrap_or_default())?;
                    let clear = decrypt_in_place(&mut file, 0, downloaded.size, &cipher)?;

                    if opened.plain_sha256.get(chunk.i as usize) != Some(&clear) {
                        bail!(
                            "Chunk {} matched its encrypted sha256 but decrypted to bytes that do not match the \
                             manifest. That points at telstore rather than at the backup. {}",
                            chunk.i + 1,
                            received(name, load(&written))
                        );
                    }
                }

                // Which failure this was is told by type: DestinationGone is the far end and
                // nothing else is, so a short chunk file is never blamed on the command.
                let pumping = write_chunk_to(stdin, &file, downloaded.size, &handed);
                tokio::select! {
                    biased;
                    result = pumping => {
                        if let Err(err) = result {
                            if err.downcast_ref::<DestinationGone>().is_none() {
                                return Err(err);
                            }
                            let exit = tokio::time::timeout(EXIT_GRACE, child.exited()).await.ok().and_then(Result::ok);
                            return Err(stopped_reading(name, load(&written), manifest.size, exit.as_ref()));
                        }
                    }
                    err = gone(child, name, &written, manifest.size) => return Err(err),
                }

                Ok(())
            }
            .await;

            // Unsaid whether the removal worked: discard_chunk_file names a file it could not remove.
            discard_chunk_file(&file_path, &*deps.write_err, manifest.chunk_size);
            interrupt::set_temp_chunk(None);
            outcome?;
        }
        Ok(())
    }
    .await;

    // Closed on every ending, so "Error: ..." never lands on top of the bar.
    progress.finish();
    looped?;

    // The one check that trusts none of the ones above it, counted from what went into the pipe.
    let total = load(&written);
    if total != manifest.size {
        bail!(
            "telstore wrote {total} bytes into {name} and the manifest records {}. Refusing to report a restore it \
             cannot account for.",
            manifest.size
        );
    }

    // EOF is how the command learns it has had every byte.
    drop(run.stdin.take());

    let exit = child.exited().await?;
    run.ended = true;

    if exit.code != Some(0) || exit.signal.is_some() {
        match &exit.signal {
            Some(signal) => bail!(
                "{name} was killed by {signal} after receiving all {}. telstore is not reporting a restore on its \
                 behalf.",
                bytes(total)
            ),
            None => bail!(
                "{name} exited {} after receiving all {}. telstore is not reporting a restore on its behalf: every \
                 byte was correct and the command still did not finish.",
                exit_code(&exit),
                bytes(total)
            ),
        }
    }

    deps.log(&format!(
        "\nDone. telstore wrote {} into {name}, which exited 0.",
        bytes(total)
    ));

    Ok(())
}

fn load(written: &AtomicU64) -> u64 {
    written.load(Ordering::SeqCst)
}

fn exit_code(exit: &Exit) -> String {
    exit.code
        .map(|code| code.to_string())
        .unwrap_or_else(|| "null".into())
}

/// Resolves only once the command has exited, always as the error that ends the run.
async fn gone(child: &Spawned, name: &str, written: &AtomicU64, total: u64) -> anyhow::Error {
    match child.exited().await {
        Ok(exit) => stopped_reading(name, load(written), total, Some(&exit)),
        Err(err) => err,
    }
}

/// What the command got before things went wrong: "half my archive" and "nothing" call for
/// different next steps.
fn received(name: &str, written: u64) -> String {
    if written == 0 {
        format!("{name} was given nothing.")
    } else {
        format!(
            "{name} had already been given {}, which was correct but is not the whole backup — whatever it did with \
             that is incomplete.",
            bytes(written)
        )
    }
}

/// A network failure mid-loop says what the command already has, not only what the network said.
fn network_failed(err: &anyhow::Error, name: &str, written: u64) -> anyhow::Error {
    anyhow::anyhow!("{err}. {}", received(name, written))
}

/// A command gone while bytes were still owed. Exit 0 included: `head -c 10` exits 0 having
/// read ten bytes of a gigabyte. `exit` is None when the pipe closed and no status is coming.
fn stopped_reading(name: &str, written: u64, total: u64, exit: Option<&Exit>) -> anyhow::Error {
    let how = match exit {
        None => "stopped reading".to_string(),
        Some(Exit {
            signal: Some(signal),
            ..
        }) => format!("was killed by {signal}"),
        Some(exit) => format!("exited {}", exit_code(exit)),
    };
    anyhow::anyhow!(
        "{name} {how} with {} of {} written into it, so it did not receive the backup. Nothing in the chat changed.",
        format_bytes(written as f64),
        format_bytes(total as f64)
    )
}
