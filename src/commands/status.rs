//! status: which config is in force, the account it logs in as, the destination, and every
//! unfinished upload, restore and buffered chunk on this machine — with the command that
//! carries each one on. It is the command someone runs *because* something is wrong, so no
//! single failure (a dead session, a damaged record, an unreadable tmp directory) may take the
//! rest of the report down with it.

use std::path::Path;

use anyhow::Result;
use serde_json::Value;

use crate::chunking::count_chunks;
use crate::cli::Options;
use crate::commands::Deps;
use crate::config::{Config, config_file, display, load_config};
use crate::js::{js_trim, len16, number_string, pad_end, value_string};
use crate::progress::{format_bytes, plural};
use crate::session::assert_logged_in;
use crate::settings::{Settings, js_number, resolve_settings};
use crate::state::{
    Listed, Record, Resume, TempChunk, can_resume, list_restores, list_states, list_temp_chunks,
    temp_dir_for,
};
use crate::text::{delete_command, describe_chat, shell_arg};
use crate::tg::{Me, close_quietly};

const LABEL_WIDTH: usize = "Destination".len() + 2;

fn row(label: &str, value: &str) -> String {
    format!("{}{value}", pad_end(label, LABEL_WIDTH))
}

/// Each unfinished transfer gets its own indented block under a heading that is its id — the
/// one string `restore` and `delete` both take.
const FIELD_WIDTH: usize = "Resume".len() + 3;

fn field(label: &str, value: &str) -> String {
    format!("  {}{value}", pad_end(label, FIELD_WIDTH))
}

fn continuation() -> String {
    " ".repeat(FIELD_WIDTH + 2)
}

/// A record field as a template literal prints it: an absent one reads `undefined`.
pub(crate) fn template(value: Option<&Value>) -> String {
    value
        .map(value_string)
        .unwrap_or_else(|| "undefined".into())
}

/// JavaScript truthiness of a record field.
pub(crate) fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// `Number(value)` for a record field, so damaged arithmetic prints `NaN` rather than failing.
fn to_number(value: Option<&Value>) -> f64 {
    match value {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => js_number(s),
        Some(_) => f64::NAN,
    }
}

/// `formatBytes(value)`: anything but a finite number is `--`.
fn record_bytes(value: Option<&Value>) -> String {
    match value {
        Some(Value::Number(n)) => format_bytes(n.as_f64().unwrap_or(f64::NAN)),
        _ => format_bytes(f64::NAN),
    }
}

/// `Object.keys(state.done ?? {}).length`.
fn done_count(value: Option<&Value>) -> u64 {
    match value {
        Some(Value::Object(map)) => map.len() as u64,
        Some(Value::Array(items)) => items.len() as u64,
        Some(Value::String(s)) => len16(s) as u64,
        _ => 0,
    }
}

/// `Math.ceil(size / chunkSize)` over whatever the record holds.
fn total_chunks(size: Option<&Value>, chunk_size: Option<&Value>) -> String {
    let (a, b) = (to_number(size), to_number(chunk_size));
    if a.is_finite() && b.is_finite() && a >= 0.0 && b > 0.0 && a == a.trunc() && b == b.trunc() {
        return count_chunks(a as u64, b as u64).to_string();
    }
    number_string((a / b).ceil())
}

fn chat_matches(chat: Option<&Value>, destination: Option<&str>) -> bool {
    match (chat, destination) {
        (Some(Value::String(chat)), Some(destination)) => chat == destination,
        _ => false,
    }
}

/// The command that carries an upload on. `--chat` is left out only when the destination in
/// force is already the chat the chunks are in: upload refuses to send the rest elsewhere, and
/// not knowing the destination counts as not matching.
fn resume_command(state: &Record, destination: Option<&str>) -> String {
    let matches = chat_matches(state.get("chat"), destination);
    // An encrypted record refuses a run without --encrypt.
    let encrypt = if truthy(state.get("enc")) {
        " --encrypt"
    } else {
        ""
    };
    let chat = if matches {
        String::new()
    } else {
        format!(" --chat {}", shell_arg(&template(state.get("chat"))))
    };

    format!(
        "telstore {}{encrypt}{chat}",
        shell_arg(&template(state.get("path")))
    )
}

/// What a stream record says produced it, and says so when it names nothing.
fn describe_stream_source(state: &Record) -> String {
    match state.get("name") {
        Some(Value::String(name)) if !js_trim(name).is_empty() => {
            format!("{name} (a command's output)")
        }
        _ => "a command's output this record does not name".into(),
    }
}

/// The chat a record's chunks went to, or None: a delete command built without one would fire
/// these message ids at whatever destination config resolves to when it is pasted.
fn record_chat(state: &Record) -> Option<String> {
    match state.get("chat") {
        Some(Value::Number(n)) if n.as_f64().is_some_and(f64::is_finite) => {
            Some(value_string(&Value::Number(n.clone())))
        }
        Some(Value::String(chat)) if !js_trim(chat).is_empty() => Some(chat.clone()),
        _ => None,
    }
}

/// Why a resume is off the table, in the words of the thing the user would have to fix.
fn no_resume(reason: &Resume) -> String {
    match reason {
        Resume::Missing => "the file is no longer there".into(),
        Resume::Changed => "the file has changed since the backup started".into(),
        Resume::NotAFile => "that path is no longer a file".into(),
        Resume::Unreadable => "the record does not name a file that can be read".into(),
        Resume::Damaged => "the record is damaged, and upload refuses to carry on from it".into(),
        Resume::Stream => "the record cannot be resumed (stream)".into(),
        Resume::Ok => "the record cannot be resumed (ok)".into(),
    }
}

/// A command is printed only when it will really resume; otherwise the reason, and the chunks
/// already sent, which are findable only by this id.
fn resume_lines(
    check: &Resume,
    state: &Record,
    destination: Option<&str>,
    done: u64,
) -> Vec<String> {
    if *check == Resume::Ok {
        return vec![field("Resume", &resume_command(state, destination))];
    }

    let mut lines = vec![field(
        "Resume",
        &format!("not possible: {}.", no_resume(check)),
    )];

    if done > 0 {
        lines.push(format!(
            "{}{done} chunk{} already in the chat, searchable by this id.",
            continuation(),
            if done == 1 { " is" } else { "s are" }
        ));
    }

    lines
}

/// The record holds an absolute target, and printing it is what makes the pasted line find
/// the .partial again from any directory.
fn restore_command(record: &Record, destination: Option<&str>) -> String {
    let matches = chat_matches(record.get("chat"), destination);
    let chat = if matches {
        String::new()
    } else {
        format!(" --chat {}", shell_arg(&template(record.get("chat"))))
    };

    format!(
        "telstore restore {} --out {}{chat}",
        shell_arg(&template(record.get("id"))),
        shell_arg(&template(record.get("target")))
    )
}

/// The .partial is the whole reason a resume is possible; an unreadable one is not a missing one.
fn restore_resume_line(record: &Record, destination: Option<&str>) -> String {
    let partial = format!("{}.partial", template(record.get("target")));

    match std::fs::metadata(&partial) {
        Ok(_) => field("Resume", &restore_command(record, destination)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => field(
            "Resume",
            "not possible: the partial download is no longer there.",
        ),
        Err(_) => field(
            "Resume",
            "not possible: the partial download cannot be read.",
        ),
    }
}

/// Buffered chunks under ~/.telstore/tmp: named, never removed — from outside the run that
/// owns one, a file being filled right now and one left by a run that died look the same.
fn temp_chunk_lines(temp: &[TempChunk], config_dir: &Path, error: Option<&str>) -> Vec<String> {
    let dir = display(&temp_dir_for(config_dir));

    // Not silence: a directory that will not open may be holding a whole chunk.
    if let Some(error) = error {
        return vec![
            String::new(),
            format!("{dir} could not be read: {error}. A backup made from a command,"),
            "or a restore into one, buffers a chunk there, so it may be holding up to a whole chunk".into(),
            "of disk.".into(),
        ];
    }

    if temp.is_empty() {
        return Vec::new();
    }

    let known: Vec<u64> = temp.iter().filter_map(|entry| entry.size).collect();
    let total: u64 = known.iter().sum();
    // "at least" rather than a total that quietly leaves a file out.
    let size = if known.len() == temp.len() {
        format_bytes(total as f64)
    } else {
        format!("at least {}", format_bytes(total as f64))
    };
    let width = temp
        .iter()
        .map(|entry| len16(&entry.name))
        .max()
        .unwrap_or(0);

    let mut lines = vec![
        String::new(),
        format!(
            "{}, {size} in all, in {dir}:",
            plural(temp.len() as u64, "chunk file")
        ),
        String::new(),
    ];

    for entry in temp {
        let held = entry
            .size
            .map(|n| format_bytes(n as f64))
            .unwrap_or_else(|| "size unknown".into());
        lines.push(format!("  {}  {held}", pad_end(&entry.name, width)));
    }

    lines.push(String::new());
    lines.push(
        "A backup made from a command, or a restore into one, buffers one chunk here while".into(),
    );
    lines
        .push("it sends or receives it and removes it afterwards, so these are either runs".into());
    lines.push(
        "happening right now or runs that were killed before they could clean up. telstore".into(),
    );
    lines.push(
        "does not remove them on its own — from outside the run that owns one it cannot".into(),
    );
    lines.push("tell those two apart. Remove one with:".into());
    lines.push(format!("  rm {}", shell_arg(&display(&temp[0].file))));

    lines
}

/// Only the kinds actually present are named: a restore is not a backup that stopped.
/// `down` prints this same count about this same directory, and uses this same function.
pub fn unfinished_count(uploads: usize, restores: usize) -> String {
    let mut parts = Vec::new();

    if uploads > 0 {
        parts.push(format!(
            "{uploads} upload{}",
            if uploads == 1 { "" } else { "s" }
        ));
    }
    if restores > 0 {
        parts.push(format!(
            "{restores} restore{}",
            if restores == 1 { "" } else { "s" }
        ));
    }

    if parts.is_empty() {
        "none".into()
    } else {
        parts.join(", ")
    }
}

fn describe_account(me: &Me) -> String {
    let name = [&me.first_name, &me.last_name]
        .into_iter()
        .filter_map(|part| part.as_deref().filter(|p| !p.is_empty()))
        .collect::<Vec<_>>()
        .join(" ");
    let non_empty = |v: &Option<String>| v.clone().filter(|s| !s.is_empty());
    let handle = non_empty(&me.username)
        .map(|u| format!(" (@{u})"))
        .unwrap_or_default();
    let shown = Some(name)
        .filter(|n| !n.is_empty())
        .or_else(|| non_empty(&me.username))
        .or_else(|| non_empty(&me.phone))
        .unwrap_or_else(|| "unknown".into());

    format!("{shown}{handle}")
}

/// The only part of the report that needs Telegram, and the only part that can fail: whatever
/// it costs, it must not take the rest of the report down with it.
async fn account_line(config: &Config, verbose: bool, deps: &Deps) -> String {
    if let Err(err) = assert_logged_in(config) {
        return err.to_string();
    }

    let client = match deps.connect(config, verbose).await {
        Ok(client) => client,
        Err(err) => return err.to_string(),
    };

    let line = match client.me().await {
        Ok(me) => describe_account(&me),
        Err(err) => format!("could not be read: {err}"),
    };
    close_quietly(&*client).await;
    line
}

pub async fn run_status(options: &Options, deps: &Deps) -> Result<()> {
    let config_dir = &deps.config_dir;
    let config = load_config(config_dir)?;
    let file = display(&config_file(config_dir));

    // A stored setting that will not parse is loud in its own row, with the rest still printed.
    let (settings, settings_error) = match resolve_settings(&options.overrides(), &config, &file) {
        Ok(settings) => (Some(settings), None),
        Err(err) => (None, Some(err.to_string())),
    };

    // Printed always: a row that shows up only when something is unusual reads as a warning.
    let session = if truthy(config.get("sealed")) {
        format!("{file} (sealed — opened with a passphrase)")
    } else {
        file.clone()
    };
    deps.log(&row("Session", &session));

    let verbose = settings.as_ref().is_some_and(|s| s.verbose);
    deps.log(&row("Account", &account_line(&config, verbose, deps).await));

    let destination = match (&settings_error, &settings) {
        (Some(err), _) => err.clone(),
        (
            None,
            Some(Settings {
                chat: Some(chat), ..
            }),
        ) => describe_chat(chat),
        _ => "none set — run \"telstore config chat @my_backups\" to set one".into(),
    };
    deps.log(&row("Destination", &destination));

    let uploads = list_states(config_dir)?;
    let restores = list_restores(config_dir)?;

    deps.log(&row(
        "Unfinished",
        &unfinished_count(uploads.len(), restores.len()),
    ));

    // Read before the records and reported after them: a machine with nothing unfinished is
    // exactly where a stranded chunk hides.
    let (temp, temp_error) = match list_temp_chunks(config_dir) {
        Ok(temp) => (temp, None),
        Err(err) => (Vec::new(), Some(err.to_string())),
    };

    // The listing after the records is printed whatever happened to them.
    let result = if !uploads.is_empty() || !restores.is_empty() {
        unfinished_lines(&uploads, &restores, settings.as_ref()).map(|lines| {
            for line in lines {
                deps.log(&line);
            }
        })
    } else {
        Ok(())
    };

    for line in temp_chunk_lines(&temp, config_dir, temp_error.as_deref()) {
        deps.log(&line);
    }

    result
}

enum Entry<'a> {
    Upload(&'a Listed),
    Restore(&'a Listed),
}

/// One indented block per unfinished transfer, newest first.
fn unfinished_lines(
    uploads: &[Listed],
    restores: &[Listed],
    settings: Option<&Settings>,
) -> Result<Vec<String>> {
    let mut lines = Vec::new();

    // A destination row that failed to parse is not the same as a match.
    let destination = settings.and_then(|s| s.chat.as_deref());

    // Newest first, by when the record last changed — when that transfer last made progress.
    let mut entries: Vec<(f64, Entry)> = uploads
        .iter()
        .map(|e| (e.mtime_ms, Entry::Upload(e)))
        .chain(restores.iter().map(|e| (e.mtime_ms, Entry::Restore(e))))
        .collect();
    entries.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));

    for (_, entry) in entries {
        lines.push(String::new());

        let listed = match entry {
            Entry::Restore(listed) => {
                let record = &listed.record;
                let or = |key: &str, fallback: &str| match record.get(key) {
                    None | Some(Value::Null) => fallback.to_string(),
                    Some(value) => value_string(value),
                };

                lines.push(format!("  {}", template(record.get("id"))));
                lines.push(field(
                    "File",
                    &format!(
                        "{}  ({})",
                        template(record.get("target")),
                        record_bytes(record.get("size"))
                    ),
                ));
                lines.push(field(
                    "Chunks",
                    &format!("{} of {} restored", or("done", "0"), or("chunks", "?")),
                ));
                lines.push(field("Chat", &describe_chat(&template(record.get("chat")))));
                lines.push(restore_resume_line(record, destination));
                continue;
            }
            Entry::Upload(listed) => listed,
        };

        let state = &listed.record;
        let resume = can_resume(&listed.key, state);
        let done = done_count(state.get("done"));

        lines.push(format!("  {}", template(state.get("id"))));

        // A stream record is not a transfer waiting to be picked up: its bytes came from a
        // command's stdout and have gone past. What it names is chunks in a chat, and the only
        // thing anyone can do with those is remove them.
        if resume == Resume::Stream {
            let chat = record_chat(state);

            // The record's claim, reported as the record's claim; null and absent alike, as
            // delete reads this same field.
            let manifest = match state.get("manifestMsgId") {
                None | Some(Value::Null) => "with no manifest naming them",
                Some(_) => "and the manifest its record names",
            };

            lines.push(field("From", &describe_stream_source(state)));
            lines.push(field(
                "Chunks",
                &format!("{} in the chat, {manifest}", plural(done, "chunk")),
            ));
            lines.push(field(
                "Chat",
                &chat
                    .as_deref()
                    .map(describe_chat)
                    .unwrap_or_else(|| "the record does not say".into()),
            ));
            lines.push(field(
                "Remove",
                &match &chat {
                    None => {
                        "not possible: the record does not say which chat the chunks are in.".into()
                    }
                    Some(chat) => delete_command(&template(state.get("id")), Some(chat)),
                },
            ));
            continue;
        }

        let total = total_chunks(state.get("size"), state.get("chunkSize"));

        lines.push(field(
            "File",
            &format!(
                "{}  ({})",
                template(state.get("path")),
                record_bytes(state.get("size"))
            ),
        ));
        lines.push(field("Chunks", &format!("{done} of {total} uploaded")));
        lines.push(field("Chat", &describe_chat(&template(state.get("chat")))));
        lines.extend(resume_lines(&resume, state, destination, done));
    }

    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::test_deps;
    use crate::config::save_config;
    use crate::fake::FakeTelegram;
    use crate::state::{
        encrypted_state_key, restore_key, save_restore, save_state, state_key, stream_key,
    };
    use serde_json::json;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("telstore-{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn obj(value: Value) -> Record {
        match value {
            Value::Object(map) => map,
            _ => unreachable!(),
        }
    }

    fn logged_in(chat: Value) -> Config {
        obj(json!({"session": "s", "apiId": 1, "apiHash": "h", "settings": {"chat": chat}}))
    }

    async fn report_with(dir: &Path, fake: &FakeTelegram, options: &Options) -> String {
        let (deps, captured) = test_deps(dir.to_path_buf(), fake.client(), vec![]);
        run_status(options, &deps).await.unwrap();
        captured.out()
    }

    async fn report(dir: &Path) -> String {
        report_with(dir, &FakeTelegram::new(), &Options::default()).await
    }

    /// A record filed under the key a real file on disk produces, as upload would.
    fn save_resumable(config_dir: &Path, name: &str, extra: Value) -> String {
        let source = temp_dir("status-source");
        let file = source.join(name);
        std::fs::write(&file, "hello").unwrap();
        let meta = std::fs::metadata(&file).unwrap();
        let path = display(&file);
        let mut state = obj(json!({
            "id": "telstore-20260905-02e053", "chat": "@my_backups", "path": path,
            "size": meta.len(), "mtimeMs": crate::js::mtime_ms(&meta), "chunkSize": 40, "done": {}
        }));
        state.extend(obj(extra));
        save_state(
            &state_key(&path, meta.len(), crate::js::mtime_ms(&meta)),
            &state,
            config_dir,
        )
        .unwrap();
        path
    }

    fn save_stream(config_dir: &Path, extra: Value) {
        let mut state = obj(json!({
            "v": 1, "kind": "stream", "id": "telstore-1", "chat": "@my_backups", "name": "a.tar",
            "chunkSize": 40, "done": {"0": {"msgId": 5, "size": 10, "sha256": "x"}}
        }));
        for (k, v) in obj(extra) {
            if v == json!("__remove__") {
                state.remove(&k);
            } else {
                state.insert(k, v);
            }
        }
        save_state(&stream_key("telstore-1"), &state, config_dir).unwrap();
    }

    #[tokio::test]
    async fn without_a_login_says_so_and_never_connects() {
        let dir = temp_dir("status");
        let fake = FakeTelegram::new();
        let text = report_with(&dir, &fake, &Options::default()).await;
        assert!(text.contains("Not logged in"), "{text}");
        assert!(fake.calls().is_empty());
    }

    #[tokio::test]
    async fn reports_account_destination_and_nothing_unfinished() {
        let dir = temp_dir("status");
        save_config(&logged_in(json!("@my_backups")), &dir).unwrap();
        let text = report(&dir).await;
        assert!(
            text.contains(&format!("Session      {}/config.json", display(&dir))),
            "{text}"
        );
        assert!(text.contains("Account      Test (@tester)"), "{text}");
        assert!(text.contains("Destination"), "{text}");
        assert!(
            text.contains("https://web.telegram.org/k/#@my_backups"),
            "{text}"
        );
        assert!(text.contains("Unfinished   none"), "{text}");
    }

    #[tokio::test]
    async fn a_failed_account_line_does_not_take_the_report_down() {
        let dir = temp_dir("status");
        save_config(&logged_in(json!("me")), &dir).unwrap();
        save_stream(&dir, json!({}));

        let (mut deps, captured) = test_deps(dir.clone(), FakeTelegram::new().client(), vec![]);
        deps.connect = Arc::new(|_, _| {
            Box::pin(async { anyhow::bail!("Session expired — run \"telstore login\".") })
        });
        run_status(&Options::default(), &deps).await.unwrap();
        let text = captured.out();
        assert!(text.contains("Account      Session expired"), "{text}");
        assert!(text.contains("Destination  me (Saved Messages)"), "{text}");
        assert!(
            text.contains("telstore delete telstore-1 --chat @my_backups"),
            "{text}"
        );

        // getMe failing is reported too, and the connection is still closed.
        let fake = FakeTelegram::new();
        fake.fail("me", anyhow::anyhow!("AUTH_KEY_UNREGISTERED"));
        let text = report_with(&dir, &fake, &Options::default()).await;
        assert!(
            text.contains("could not be read: AUTH_KEY_UNREGISTERED"),
            "{text}"
        );
        assert!(fake.state.lock().unwrap().disconnected);
    }

    #[tokio::test]
    async fn lists_each_unfinished_upload_with_how_far_it_got() {
        let dir = temp_dir("status");
        save_config(&logged_in(json!("@my_backups")), &dir).unwrap();
        let state = obj(json!({
            "id": "telstore-20260905-02e053", "chat": "@my_backups", "path": "/home/ai/data.tar",
            "size": 100, "mtimeMs": 1, "chunkSize": 40, "done": {"0": {}, "1": {}}
        }));
        save_state("aaa", &state, &dir).unwrap();
        let text = report(&dir).await;
        assert!(text.contains("  telstore-20260905-02e053"), "{text}");
        assert!(
            text.contains("  File     /home/ai/data.tar  (100 B)"),
            "{text}"
        );
        assert!(text.contains("  Chunks   2 of 3 uploaded"), "{text}");
        assert!(text.contains("Unfinished   1 upload"), "{text}");
        // The key does not match the file, which is not there either.
        assert!(
            text.contains("not possible: the file is no longer there."),
            "{text}"
        );
        assert!(
            text.contains("2 chunks are already in the chat, searchable by this id."),
            "{text}"
        );
    }

    #[tokio::test]
    async fn resume_commands_carry_chat_and_encrypt_only_when_needed() {
        let dir = temp_dir("status");
        save_config(&logged_in(json!("@my_backups")), &dir).unwrap();
        let file = save_resumable(&dir, "my data.tar", json!({}));
        let text = report(&dir).await;
        assert!(
            text.contains(&format!("  Resume   telstore '{file}'\n")),
            "{text}"
        );
        assert!(!text.contains("--chat"), "{text}");

        let dir = temp_dir("status");
        save_config(&logged_in(json!("@elsewhere")), &dir).unwrap();
        let file = save_resumable(&dir, "data.tar", json!({}));
        assert!(
            report(&dir)
                .await
                .contains(&format!("Resume   telstore {file} --chat @my_backups\n"))
        );

        // A destination that cannot be read is not a match.
        let dir = temp_dir("status");
        save_config(&logged_in(json!(42.5)), &dir).unwrap();
        save_resumable(&dir, "data.tar", json!({}));
        let text = report(&dir).await;
        assert!(text.contains("Destination  Invalid chat in"), "{text}");
        assert!(text.contains(" --chat @my_backups\n"), "{text}");

        // An encrypted record is resumed with --encrypt.
        let dir = temp_dir("status");
        save_config(&logged_in(json!("@my_backups")), &dir).unwrap();
        let file = dir.join("data.tar");
        std::fs::write(&file, vec![0u8; 1000]).unwrap();
        let meta = std::fs::metadata(&file).unwrap();
        let path = display(&file);
        let state = obj(json!({
            "id": "telstore-20260914-ab12cd", "chat": "@my_backups", "path": path, "size": meta.len(),
            "mtimeMs": crate::js::mtime_ms(&meta), "chunkSize": 400, "enc": {"salt": "0", "check": "0"}, "done": {}
        }));
        save_state(
            &encrypted_state_key(&path, meta.len(), crate::js::mtime_ms(&meta)),
            &state,
            &dir,
        )
        .unwrap();
        assert!(
            report(&dir)
                .await
                .contains(&format!("Resume   telstore {path} --encrypt\n"))
        );
    }

    #[tokio::test]
    async fn a_changed_file_says_so_instead_of_offering_a_command() {
        let dir = temp_dir("status");
        save_config(&logged_in(json!("@my_backups")), &dir).unwrap();
        let file = save_resumable(&dir, "data.tar", json!({}));
        std::fs::write(&file, "hello, changed").unwrap();
        let text = report(&dir).await;
        assert!(
            text.contains("not possible: the file has changed since the backup started."),
            "{text}"
        );
        assert!(!text.contains("already in the chat"), "{text}");
    }

    #[tokio::test]
    async fn stream_records_are_leftover_chunks_with_a_remove_command() {
        let dir = temp_dir("status");
        save_config(&logged_in(json!("@my_backups")), &dir).unwrap();
        save_stream(&dir, json!({}));
        let text = report(&dir).await;
        assert!(
            text.contains("  From     a.tar (a command's output)"),
            "{text}"
        );
        assert!(
            text.contains("  Chunks   1 chunk in the chat, with no manifest naming them"),
            "{text}"
        );
        assert!(
            text.contains("  Remove   telstore delete telstore-1 --chat @my_backups\n"),
            "{text}"
        );
        assert!(
            !text.contains("Resume") && !text.contains("undefined") && !text.contains("NaN"),
            "{text}"
        );

        save_stream(&dir, json!({"chat": "my chat", "manifestMsgId": 900}));
        let text = report(&dir).await;
        assert!(text.contains("--chat 'my chat'\n"), "{text}");
        assert!(text.contains("and the manifest its record names"), "{text}");

        save_stream(
            &dir,
            json!({"chat": "__remove__", "name": "__remove__", "manifestMsgId": null}),
        );
        let text = report(&dir).await;
        assert!(text.contains("with no manifest naming them"), "{text}");
        assert!(
            text.contains("a command's output this record does not name"),
            "{text}"
        );
        assert!(
            text.contains("not possible: the record does not say which chat the chunks are in."),
            "{text}"
        );
        assert!(
            !text.contains("telstore delete") && !text.contains("undefined"),
            "{text}"
        );
    }

    fn save_restore_record(config_dir: &Path, target: &str, chat: &str) {
        let record = json!({
            "v": 1, "id": "telstore-20260901-7c1b40", "target": target, "chat": chat,
            "size": 1000, "chunks": 7, "done": 4
        });
        save_restore(
            &restore_key("telstore-20260901-7c1b40", target),
            &record,
            config_dir,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn names_an_unfinished_restore_and_how_to_carry_it_on() {
        let dir = temp_dir("status");
        save_config(&logged_in(json!("@my_backups")), &dir).unwrap();
        let out = temp_dir("status-target");
        let target = display(&out.join("out.tar"));
        std::fs::write(format!("{target}.partial"), "x").unwrap();
        save_restore_record(&dir, &target, "@my_backups");
        let text = report(&dir).await;
        assert!(text.contains("Unfinished   1 restore"), "{text}");
        assert!(text.contains("  Chunks   4 of 7 restored"), "{text}");
        assert!(
            text.contains(&format!(
                "  Resume   telstore restore telstore-20260901-7c1b40 --out {target}\n"
            )),
            "{text}"
        );

        save_restore_record(&dir, &target, "@other");
        assert!(report(&dir).await.contains(" --chat @other\n"));

        std::fs::remove_file(format!("{target}.partial")).unwrap();
        let text = report(&dir).await;
        assert!(
            text.contains("not possible: the partial download is no longer there."),
            "{text}"
        );
        assert!(!text.contains("telstore restore"), "{text}");
    }

    #[tokio::test]
    async fn damaged_records_do_not_take_the_report_down() {
        let dir = temp_dir("status");
        save_config(&logged_in(json!("@my_backups")), &dir).unwrap();
        let state = obj(json!({
            "id": "telstore-damaged", "chat": "@my_backups", "path": null, "size": "not-a-number",
            "mtimeMs": 1, "chunkSize": 40, "done": {}
        }));
        save_state("aaa", &state, &dir).unwrap();
        save_resumable(&dir, "data.tar", json!({"id": "telstore-fine"}));
        std::fs::write(
            dir.join("state").join("restore-deadbeef.json"),
            "{ not json",
        )
        .unwrap();
        let text = report(&dir).await;
        assert!(text.contains("Test (@tester)"), "{text}");
        assert!(text.contains("Unfinished   2 uploads"), "{text}");
        assert!(
            text.contains("telstore-damaged") && text.contains("telstore-fine"),
            "{text}"
        );
        assert!(text.contains("File     null  (--)"), "{text}");
        assert!(
            text.contains("not possible: the record does not name a file that can be read."),
            "{text}"
        );
    }

    #[tokio::test]
    async fn buffered_chunks_are_named_and_a_bad_tmp_is_reported() {
        let dir = temp_dir("status");
        save_config(&logged_in(json!("@my_backups")), &dir).unwrap();
        assert!(!report(&dir).await.contains("chunk file"));

        let tmp = temp_dir_for(&dir);
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(
            tmp.join("telstore-20260909-94ebc5-2.chunk"),
            vec![0u8; 2048],
        )
        .unwrap();
        let text = report(&dir).await;
        assert!(text.contains("Unfinished   none"), "{text}");
        assert!(
            text.contains(&format!(
                "1 chunk file, 2.0 KB in all, in {}:",
                display(&tmp)
            )),
            "{text}"
        );
        assert!(
            text.contains(&format!(
                "  rm {}/telstore-20260909-94ebc5-2.chunk",
                display(&tmp)
            )),
            "{text}"
        );

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(tmp.join("nowhere"), tmp.join("telstore-1-9.chunk"))
                .unwrap();
            let text = report(&dir).await;
            assert!(text.contains("at least 2.0 KB in all"), "{text}");
            assert!(
                text.contains("telstore-1-9.chunk                size unknown"),
                "{text}"
            );
        }

        std::fs::remove_dir_all(&tmp).unwrap();
        std::fs::write(&tmp, "not a directory").unwrap();
        let text = report(&dir).await;
        assert!(text.contains("Test (@tester)"), "{text}");
        assert!(
            text.contains(&format!("{} could not be read: ", display(&tmp))),
            "{text}"
        );
        assert!(text.contains("holding up to a whole chunk"), "{text}");
    }

    #[tokio::test]
    async fn names_a_sealed_session() {
        let dir = temp_dir("status");
        save_config(&obj(json!({"sealed": "tls1.abc"})), &dir).unwrap();
        let (mut deps, captured) = test_deps(dir.clone(), FakeTelegram::new().client(), vec![]);
        deps.connect = Arc::new(|_, _| Box::pin(async { anyhow::bail!("wrong passphrase") }));
        run_status(&Options::default(), &deps).await.unwrap();
        assert!(
            captured
                .out()
                .contains("config.json (sealed — opened with a passphrase)")
        );
    }

    #[test]
    fn counts_and_accounts() {
        assert_eq!(unfinished_count(0, 0), "none");
        assert_eq!(unfinished_count(2, 1), "2 uploads, 1 restore");
        let me = Me {
            first_name: Some("Sho".into()),
            username: Some("shovity".into()),
            ..Default::default()
        };
        assert_eq!(describe_account(&me), "Sho (@shovity)");
        assert_eq!(
            describe_account(&Me {
                phone: Some("123".into()),
                ..Default::default()
            }),
            "123"
        );
        assert_eq!(describe_account(&Me::default()), "unknown");
    }
}
