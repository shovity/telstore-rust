//! What Ctrl-C does, and the process-wide facts it needs to say the right thing: which command
//! is running, which backup it is on, whether there is a stream upload to unwind, which
//! temporary file to give back and which child process to stop.

use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::text::{Finished, InterruptContext, interrupt_message};

pub const SIGINT_EXIT_CODE: i32 = 130;

/// How long the process waits for a run to unwind itself before it stops waiting.
const CLEANUP_DEADLINE: Duration = Duration::from_secs(60);

pub type Abort = Arc<dyn Fn() + Send + Sync>;
pub type Kill = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct Global {
    command: Option<String>,
    backup_id: Option<String>,
    streaming: bool,
    chat: Option<String>,
    abort: Option<Abort>,
    interrupting: bool,
    settled: bool,
    leaving: bool,
    temp_chunk: Option<PathBuf>,
    kill_child: Option<Kill>,
    finished: Vec<Finished>,
}

static STATE: Mutex<Option<Global>> = Mutex::new(None);

fn with<T>(f: impl FnOnce(&mut Global) -> T) -> T {
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    f(guard.get_or_insert_with(Global::default))
}

pub fn set_command(command: &str) {
    with(|g| g.command = Some(command.to_string()));
}

pub fn set_backup_id(id: &str) {
    with(|g| g.backup_id = Some(id.to_string()));
}

/// No backup in flight any more: a batch between two ids has no file to carry on from.
pub fn clear_backup_id() {
    with(|g| g.backup_id = None);
}

pub fn set_streaming(streaming: bool) {
    with(|g| g.streaming = streaming);
}

/// A stream upload that has something in the chat and a way to unwind it.
pub fn set_abortable(abort: Option<Abort>, chat: Option<String>) {
    with(|g| {
        g.abort = abort;
        g.chat = chat;
    });
}

pub fn set_temp_chunk(file: Option<PathBuf>) {
    with(|g| g.temp_chunk = file);
}

pub fn set_child_killer(kill: Option<Kill>) {
    with(|g| g.kill_child = kill);
}

pub fn push_finished(item: Finished) {
    with(|g| g.finished.push(item));
}

/// The run is over: nothing after this is something Ctrl-C can be about.
pub fn settle() {
    with(|g| {
        g.settled = true;
        g.abort = None;
    });
}

pub fn is_interrupting() -> bool {
    with(|g| g.interrupting)
}

fn stop_child() {
    let kill = with(|g| g.kill_child.take());
    if let Some(kill) = kill {
        kill();
    }
}

/// Local and synchronous, because anything awaited here would be waiting on the run this
/// exit exists to stop waiting for.
fn drop_temp_chunk() -> String {
    let Some(file) = with(|g| g.temp_chunk.take()) else {
        return String::new();
    };
    match std::fs::remove_file(&file) {
        Ok(()) => String::new(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => format!(
            "\nThe temporary file telstore was writing is still on this machine: {} ({err}). Nothing needs it — \
             remove it by hand.\n",
            file.display()
        ),
    }
}

/// Puts the terminal back the way a person can type into it.
pub fn restore_terminal() {
    let _ = crossterm::terminal::disable_raw_mode();
}

fn leave(message: String) -> ! {
    stop_child();

    let already = with(|g| std::mem::replace(&mut g.leaving, true));
    if already {
        std::process::exit(SIGINT_EXIT_CODE);
    }

    let mut err = std::io::stderr();
    let _ = err.write_all((message + &drop_temp_chunk()).as_bytes());
    let _ = err.flush();
    let _ = std::io::stdout().flush();
    std::process::exit(SIGINT_EXIT_CODE);
}

fn message(again: bool, stream: Option<bool>) -> String {
    with(|g| {
        interrupt_message(
            g.command.as_deref(),
            &InterruptContext {
                backup_id: g.backup_id.as_deref(),
                done: &g.finished,
                stream: stream.unwrap_or(g.streaming),
                again,
                chat: if again { g.chat.as_deref() } else { None },
            },
        )
    })
}

fn leave_now() -> ! {
    leave(message(true, Some(true)))
}

/// Everything Ctrl-C leads to. Returns only when a stream upload was asked to unwind itself;
/// every other path ends the process.
pub fn handle_sigint() {
    restore_terminal();

    if with(|g| g.settled) {
        leave(interrupt_message(
            None,
            &InterruptContext {
                backup_id: None,
                done: &[],
                stream: false,
                again: false,
                chat: None,
            },
        ));
    }

    // A second Ctrl-C is someone saying they will not wait.
    if with(|g| g.interrupting) {
        leave_now();
    }

    let Some(abort) = with(|g| g.abort.clone()) else {
        leave(message(false, None));
    };

    with(|g| g.interrupting = true);
    let text = message(false, Some(true));
    let _ = std::io::stderr().write_all(text.as_bytes());

    // The deadline: a rollback that cannot reach Telegram does not get to hold the terminal
    // forever.
    std::thread::spawn(|| {
        std::thread::sleep(CLEANUP_DEADLINE);
        if !with(|g| g.settled) {
            leave_now();
        }
    });

    abort();
}

/// Listens for Ctrl-C for the rest of the process.
pub fn install() {
    tokio::spawn(async {
        loop {
            if tokio::signal::ctrl_c().await.is_err() {
                return;
            }
            handle_sigint();
        }
    });
}
