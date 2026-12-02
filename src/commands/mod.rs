//! The commands, one module each, and what every one of them is handed: where the config
//! lives, how to reach Telegram, where its words go and how it asks questions. Tests replace
//! any of it.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use anyhow::Result;

use crate::config::Config;
use crate::password::NewPassword;
use crate::retry::RetryOptions;
use crate::tg::Client;

pub mod config_cmd;
pub mod delete;
pub mod down;
pub mod join;
pub mod list;
pub mod login;
pub mod logout;
pub mod restore;
pub mod restore_stream;
pub mod status;
pub mod token_cmd;
pub mod upload;
pub mod upload_stream;
pub mod verify;

pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;
pub type Line = Arc<dyn Fn(&str) + Send + Sync>;
pub type ConnectFn = Arc<dyn Fn(Config, bool) -> BoxFuture<Result<Client>> + Send + Sync>;
pub type AskFn = Arc<dyn Fn(&str) -> Result<String> + Send + Sync>;
pub type ConfirmFn = Arc<dyn Fn(&str) -> Result<bool> + Send + Sync>;
pub type NewPasswordFn = Arc<dyn Fn() -> Result<NewPassword> + Send + Sync>;

#[derive(Clone)]
pub struct Deps {
    pub config_dir: PathBuf,
    pub connect: ConnectFn,
    /// `console.log`: the text plus a newline, on stdout.
    pub log: Line,
    /// Raw text on stdout, no newline added.
    pub write_out: Line,
    /// Raw text on stderr, no newline added.
    pub write_err: Line,
    pub retry: RetryOptions,
    pub part_size: u64,
    /// Whether stdin is a terminal someone can type into.
    pub interactive: bool,
    /// A plain question on stdout.
    pub ask: AskFn,
    /// A masked question on stdout (a conversation such as login).
    pub ask_secret: AskFn,
    /// A masked single question on stderr (a password, a passphrase).
    pub read_secret: AskFn,
    /// A yes/no question; anything but a yes is a no.
    pub confirm: ConfirmFn,
    pub ask_new_password: NewPasswordFn,
}

fn write_stdout(text: &str) {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
}

fn write_stderr(text: &str) {
    use std::io::Write;
    let mut err = std::io::stderr().lock();
    let _ = err.write_all(text.as_bytes());
    let _ = err.flush();
}

impl Deps {
    /// The real machine: `~/.telstore`, Telegram, the terminal.
    pub fn real() -> Self {
        Self {
            config_dir: crate::config::default_config_dir(),
            connect: Arc::new(|config, verbose| {
                Box::pin(async move { crate::telegram::connect(&config, verbose).await })
            }),
            log: Arc::new(|line| write_stdout(&format!("{line}\n"))),
            write_out: Arc::new(write_stdout),
            write_err: Arc::new(write_stderr),
            retry: RetryOptions::default(),
            part_size: crate::chunking::PART_SIZE,
            interactive: crate::prompt::stdin_is_tty(),
            ask: Arc::new(crate::prompt::ask),
            ask_secret: Arc::new(crate::prompt::ask_secret),
            read_secret: Arc::new(crate::prompt::read_secret),
            confirm: Arc::new(crate::prompt::ask_confirm),
            ask_new_password: Arc::new(crate::password::ask_new_password),
        }
    }

    pub async fn connect(&self, config: &Config, verbose: bool) -> Result<Client> {
        (self.connect)(config.clone(), verbose).await
    }

    pub fn log(&self, line: &str) {
        (self.log)(line)
    }

    pub fn err(&self, text: &str) {
        (self.write_err)(text)
    }

    pub fn out(&self, text: &str) {
        (self.write_out)(text)
    }
}

/// What a test run printed, and the deps that print into it.
#[derive(Clone, Default)]
pub struct Captured {
    pub out: Arc<Mutex<String>>,
    pub err: Arc<Mutex<String>>,
}

impl Captured {
    pub fn out(&self) -> String {
        self.out.lock().unwrap().clone()
    }

    pub fn err(&self) -> String {
        self.err.lock().unwrap().clone()
    }
}

/// Deps for a test: a config directory of its own, the given fake Telegram, every word
/// captured, no terminal, fast retries, and questions answered from `answers` in order.
pub fn test_deps(config_dir: PathBuf, client: Client, answers: Vec<String>) -> (Deps, Captured) {
    let captured = Captured::default();
    let out = captured.out.clone();
    let out2 = captured.out.clone();
    let err = captured.err.clone();
    let answers = Arc::new(Mutex::new(std::collections::VecDeque::from(answers)));
    let next = {
        let answers = answers.clone();
        move |_: &str| -> Result<String> {
            Ok(answers.lock().unwrap().pop_front().unwrap_or_default())
        }
    };
    let next2 = next.clone();
    let next3 = next.clone();
    let next4 = next.clone();
    let deps = Deps {
        config_dir,
        connect: Arc::new(move |_, _| {
            let client = client.clone();
            Box::pin(async move { Ok(client) })
        }),
        log: Arc::new(move |line| out.lock().unwrap().push_str(&format!("{line}\n"))),
        write_out: Arc::new(move |text| out2.lock().unwrap().push_str(text)),
        write_err: Arc::new(move |text| err.lock().unwrap().push_str(text)),
        retry: RetryOptions {
            attempts: 2,
            base_delay_ms: 1,
            on_retry: None,
            stall_ms: 5_000,
        },
        part_size: crate::chunking::PART_SIZE,
        interactive: false,
        ask: Arc::new(next),
        ask_secret: Arc::new(next2),
        read_secret: Arc::new(next3),
        confirm: Arc::new(move |q| Ok(next4(q)?.trim().to_lowercase().starts_with('y'))),
        ask_new_password: Arc::new(|| anyhow::bail!("No password in this test.")),
    };
    (deps, captured)
}

/// The outcome of a batch: how many items failed. The exit code carries it out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Batch {
    pub failed: usize,
}

/// The error a stream upload ends with when Ctrl-C asked it to stop and it unwound itself:
/// it has already said so, and put the chat back as it found it.
#[derive(Debug)]
pub struct Interrupted;

impl std::fmt::Display for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Interrupted.")
    }
}

impl std::error::Error for Interrupted {}
