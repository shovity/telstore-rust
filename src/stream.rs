//! Moving bytes between telstore and a command it runs: the producer an upload reads from, the
//! consumer a restore writes into, and the temporary chunk file in between.

use std::fs::File;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use crate::fsio::{read_exactly, write_exactly};
use crate::progress::format_bytes;

/// A command telstore started. stderr is inherited, never captured: a failing producer explains
/// itself in its own words, on the stream the user is already watching.
pub struct Spawned {
    pub stdout: Option<ChildStdout>,
    pub stdin: Option<ChildStdin>,
    child: Arc<Mutex<Child>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exit {
    pub code: Option<i32>,
    pub signal: Option<String>,
}

impl Exit {
    fn from_status(status: ExitStatus) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            if let Some(sig) = status.signal() {
                return Exit {
                    code: None,
                    signal: Some(signal_name(sig)),
                };
            }
        }
        Exit {
            code: status.code(),
            signal: None,
        }
    }
}

impl Exit {
    pub fn signal_name(&self) -> Option<&str> {
        self.signal.as_deref()
    }
}

#[cfg(unix)]
fn signal_name(sig: i32) -> String {
    match sig {
        1 => "SIGHUP",
        2 => "SIGINT",
        3 => "SIGQUIT",
        6 => "SIGABRT",
        9 => "SIGKILL",
        13 => "SIGPIPE",
        15 => "SIGTERM",
        _ => return format!("SIG{sig}"),
    }
    .to_string()
}

impl Exit {
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Pipe {
    /// The command writes, telstore reads (an upload).
    Stdout,
    /// telstore writes, the command reads (a restore).
    Stdin,
}

pub fn spawn_command(argv: &[String], pipe: Pipe) -> Result<Spawned> {
    let (command, args) = argv
        .split_first()
        .ok_or_else(|| anyhow!("Nothing to run."))?;
    let mut cmd = Command::new(command);
    cmd.args(args).stderr(Stdio::inherit());
    match pipe {
        Pipe::Stdout => {
            cmd.stdin(Stdio::null()).stdout(Stdio::piped());
        }
        Pipe::Stdin => {
            cmd.stdin(Stdio::piped()).stdout(Stdio::inherit());
        }
    }
    let mut child = cmd.spawn().map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            anyhow!("Cannot run {command}: no such command on this machine.")
        } else {
            anyhow!("Cannot run {command}: {err}")
        }
    })?;
    let stdout = child.stdout.take();
    let stdin = child.stdin.take();
    Ok(Spawned {
        stdout,
        stdin,
        child: Arc::new(Mutex::new(child)),
    })
}

impl Spawned {
    /// Waits for the command to exit.
    pub async fn exited(&self) -> Result<Exit> {
        loop {
            {
                let mut child = self.child.lock().unwrap();
                if let Some(status) = child.try_wait()? {
                    return Ok(Exit::from_status(status));
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Stops the command. Synchronous, so a Ctrl-C handler can call it.
    pub fn killer(&self) -> impl FnOnce() + Send + 'static {
        let child = self.child.clone();
        move || {
            if let Ok(mut child) = child.lock() {
                let _ = child.start_kill();
            }
        }
    }

    pub fn kill(&self) {
        if let Ok(mut child) = self.child.lock() {
            let _ = child.start_kill();
        }
    }
}

const READ_SIZE: usize = 64 * 1024;

/// One reader over the life of an upload: the bytes a chunk did not want are the first bytes
/// of the next chunk. Pulling only when a chunk is being filled is the backpressure: while a
/// chunk uploads, the producer blocks on its own write.
pub struct ChunkReader {
    source: Option<Box<dyn AsyncRead + Unpin + Send>>,
    pending: Vec<u8>,
    ended: bool,
    error: Option<String>,
}

pub struct Filled {
    pub bytes: u64,
    pub eof: bool,
}

impl ChunkReader {
    pub fn new(source: impl AsyncRead + Unpin + Send + 'static) -> Self {
        Self {
            source: Some(Box::new(source)),
            pending: Vec::new(),
            ended: false,
            error: None,
        }
    }

    /// Writes at most `limit` bytes into `file` from its start. `eof` means the stream is
    /// finished and there will never be more. An error from the source is sticky: every later
    /// call fails with it rather than reporting a clean end.
    pub async fn fill(&mut self, file: &File, limit: u64) -> Result<Filled> {
        if let Some(err) = &self.error {
            bail!("{err}");
        }

        let mut bytes = 0u64;
        let mut buffer = vec![0u8; READ_SIZE];

        while bytes < limit {
            if self.pending.is_empty() {
                if self.ended {
                    break;
                }
                let Some(source) = self.source.as_mut() else {
                    self.ended = true;
                    break;
                };
                let n = match source.read(&mut buffer).await {
                    Ok(n) => n,
                    Err(err) => {
                        let message = err.to_string();
                        self.error = Some(message.clone());
                        bail!(message);
                    }
                };
                if n == 0 {
                    self.ended = true;
                    break;
                }
                self.pending.extend_from_slice(&buffer[..n]);
            }

            let room = (limit - bytes) as usize;
            let take = self.pending.len().min(room);
            write_exactly(file, &self.pending[..take], bytes)?;
            bytes += take as u64;
            self.pending.drain(..take);
        }

        Ok(Filled {
            bytes,
            eof: self.ended && self.pending.is_empty(),
        })
    }

    /// What a failed upload calls on the way out: releases the source, so a producer blocked
    /// on a pipe nobody reads stops being blocked. An abort is not an end.
    pub fn close(&mut self) {
        if self.error.is_none() {
            self.error = Some(
                "The stream was closed before it ended, so nothing more can be read from it."
                    .into(),
            );
        }
        self.pending.clear();
        self.source = None;
    }
}

/// A destination that has gone away, told apart from a short chunk file by type.
#[derive(Debug)]
pub struct DestinationGone {
    pub message: String,
}

impl std::fmt::Display for DestinationGone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for DestinationGone {}

impl DestinationGone {
    pub fn new(cause: Option<&std::io::Error>) -> Self {
        Self {
            message: match cause {
                None => "The destination closed before the chunk was through.".into(),
                Some(err) => format!(
                    "The destination stopped accepting bytes: {}",
                    node_io_message(err)
                ),
            },
        }
    }
}

/// How Node words the error a write into a closed pipe meets.
pub fn node_io_message(err: &std::io::Error) -> String {
    if err.kind() == std::io::ErrorKind::BrokenPipe {
        return "write EPIPE".into();
    }
    err.to_string()
}

/// Hands `length` bytes of the chunk file to a command's stdin, leaving the destination open
/// for the next chunk. A destination that stops reading is a `DestinationGone`; a chunk file
/// shorter than `length` is its own error.
pub async fn write_chunk_to(
    writable: &mut ChildStdin,
    file: &File,
    length: u64,
    on_progress: &(dyn Fn(u64) + Send + Sync),
) -> Result<()> {
    if length == 0 {
        return Ok(());
    }

    let mut seen = 0u64;
    let mut short = false;
    while seen < length {
        let want = (READ_SIZE as u64).min(length - seen) as usize;
        let bytes = match read_exactly(file, want, seen) {
            Ok(bytes) => bytes,
            Err(_) => {
                // Take what is there, so the count says how far the file reached.
                let size = file.metadata().map(|m| m.len()).unwrap_or(seen);
                if size > seen {
                    let rest = read_exactly(file, (size - seen) as usize, seen)?;
                    write_all(writable, &rest).await?;
                    on_progress(rest.len() as u64);
                    seen += rest.len() as u64;
                }
                short = true;
                break;
            }
        };
        write_all(writable, &bytes).await?;
        seen += bytes.len() as u64;
        on_progress(bytes.len() as u64);
    }

    if short || seen != length {
        bail!(
            "The chunk file held {seen} bytes, but {length} were asked for — the chunk is shorter than the manifest \
             says it should be. Refusing to hand the destination a truncated stream and call it done."
        );
    }
    Ok(())
}

async fn write_all(writable: &mut ChildStdin, bytes: &[u8]) -> Result<()> {
    writable
        .write_all(bytes)
        .await
        .map_err(|err| anyhow::Error::new(DestinationGone::new(Some(&err))))?;
    writable
        .flush()
        .await
        .map_err(|err| anyhow::Error::new(DestinationGone::new(Some(&err))))?;
    Ok(())
}

/// The borrowing ends whether the chunk went out or the run fell over on it. A removal that
/// fails is said on stderr rather than thrown over the error already on its way out.
pub fn discard_chunk_file(file: &std::path::Path, write_err: &dyn Fn(&str), chunk_size: u64) {
    match std::fs::remove_file(file) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => write_err(&format!(
            "\nCould not remove the temporary chunk file {}: {err}. It holds up to {} and telstore will not try again \
             — remove it by hand.\n",
            file.display(),
            format_bytes(chunk_size as f64)
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fills_chunks_across_reads() {
        let data: Vec<u8> = (0..200_000u32).map(|n| n as u8).collect();
        let mut reader = ChunkReader::new(std::io::Cursor::new(data.clone()));
        let dir = std::env::temp_dir().join(format!("telstore-stream-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("c");
        let mut out = Vec::new();
        loop {
            let file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .read(true)
                .write(true)
                .open(&path)
                .unwrap();
            let filled = reader.fill(&file, 70_000).await.unwrap();
            out.extend(std::fs::read(&path).unwrap());
            if filled.eof {
                break;
            }
        }
        assert_eq!(out, data);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn runs_a_command_and_reads_its_exit() {
        let spawned = spawn_command(
            &["sh".into(), "-c".into(), "printf hi; exit 3".into()],
            Pipe::Stdout,
        )
        .unwrap();
        let mut out = String::new();
        spawned
            .stdout
            .unwrap()
            .read_to_string(&mut out)
            .await
            .unwrap();
        assert_eq!(out, "hi");
        let spawned_exit =
            spawn_command(&["sh".into(), "-c".into(), "exit 3".into()], Pipe::Stdout).unwrap();
        assert_eq!(spawned_exit.exited().await.unwrap().code, Some(3));
        let missing = spawn_command(&["no-such-command-telstore".into()], Pipe::Stdout);
        assert_eq!(
            missing.err().unwrap().to_string(),
            "Cannot run no-such-command-telstore: no such command on this machine."
        );
    }
}
