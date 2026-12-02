//! down: removes everything telstore keeps on this machine, after naming what is about to go
//! and asking once (unless --yes). It never opens a connection: it is run on machines somebody
//! is finished with, often with no network and sometimes no longer trusted.

use std::path::Path;

use anyhow::{Result, bail};
use serde_json::Value;

use crate::cli::Options;
use crate::commands::Deps;
use crate::commands::status::{template, truthy, unfinished_count};
use crate::config::{Config, display, home_dir, load_config, stored_settings};
use crate::js::{js_trim, len16, pad_end, value_string};
use crate::state::{Listed, Record, list_restores, list_states};
use crate::text::{delete_command, describe_chat, shell_arg};

const LABEL_WIDTH: usize = "Destination".len() + 2;

fn row(label: &str, value: &str) -> String {
    format!("  {}{value}", pad_end(label, LABEL_WIDTH))
}

/// The path a recursive remove walks is derived, not typed — an empty HOME is all it takes —
/// so a home directory or a filesystem root is refused by name.
fn refuse_dangerous_target(dir: &Path) -> Result<()> {
    if dir == home_dir() || dir.parent().is_none() {
        bail!(
            "telstore refuses to remove {}: that is a home directory or a filesystem root, not a telstore \
             config directory. Nothing was removed.",
            display(dir)
        );
    }
    Ok(())
}

/// The config is read to describe it, never to trust it: a corrupt one tells the user to
/// delete it, and this is the command that does that.
fn describe_config(config_dir: &Path) -> (Config, Option<String>) {
    match load_config(config_dir) {
        Ok(config) => (config, None),
        Err(err) => (Config::new(), Some(err.to_string())),
    }
}

/// The load error itself is not quoted: its advice is what this command is in the middle of doing.
fn session_line(config: &Config, error: bool) -> &'static str {
    if error {
        return "cannot be read — whatever is in that file, it goes with the rest";
    }
    if truthy(config.get("sealed")) {
        return "sealed — the api_id and api_hash are inside it, so they go too";
    }
    if truthy(config.get("session")) {
        return "stored here in plain text — api_id and api_hash go with it";
    }
    "not logged in"
}

/// What an unfinished upload was of, for either kind of record. Blank is treated as absent:
/// nothing goes unnamed before a recursive remove.
fn describe_record_source(state: &Record) -> String {
    if let Some(Value::String(path)) = state.get("path")
        && !js_trim(path).is_empty()
    {
        return path.clone();
    }
    if let Some(Value::String(name)) = state.get("name")
        && !js_trim(name).is_empty()
    {
        return format!("{name} (a command's output)");
    }
    "a record that does not say what it was backing up".into()
}

/// The last thing anything will say about a stream record's chunks. A record that cannot say
/// where they went gets no command rather than a chatless one `delete` would aim from config.
fn remove_command(state: &Record) -> Option<String> {
    let chat = match state.get("chat") {
        None | Some(Value::Null) => String::new(),
        Some(chat) => js_trim(&value_string(chat)).to_string(),
    };

    if chat.is_empty() {
        return None;
    }

    Some(delete_command(&template(state.get("id")), Some(&chat)))
}

/// Only .partial files actually on disk: pointing at one that is gone sends somebody looking
/// for nothing.
fn stranded_partials(restores: &[Listed]) -> Vec<(String, &Record)> {
    restores
        .iter()
        .filter_map(|listed| {
            let partial = format!("{}.partial", template(listed.record.get("target")));
            std::fs::metadata(&partial)
                .ok()
                .map(|_| (partial, &listed.record))
        })
        .collect()
}

/// Everything in the directory telstore did not put there: it goes too, but not unnamed.
fn foreign_entries(config_dir: &Path) -> Vec<String> {
    const OURS: [&str; 4] = ["config.json", "config.json.tmp", "state", "tmp"];

    match std::fs::read_dir(config_dir) {
        Ok(entries) => entries
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| !OURS.contains(&name.as_str()))
            .collect(),
        Err(_) => Vec::new(),
    }
}

pub async fn run_down(args: &[String], options: &Options, deps: &Deps) -> Result<()> {
    let config_dir = &deps.config_dir;
    let dir = display(config_dir);

    // `telstore down <backup-id>` is somebody reaching for `delete`; obeying it would wipe the machine.
    if !args.is_empty() {
        bail!(
            "down takes no arguments, but got \"{}\". It removes everything on this machine or nothing. To \
             remove one backup from Telegram, use \"telstore delete <backup-id>\".",
            args.join(" ")
        );
    }

    refuse_dangerous_target(config_dir)?;

    if let Err(err) = std::fs::metadata(config_dir) {
        if err.kind() != std::io::ErrorKind::NotFound {
            return Err(err.into());
        }
        deps.log(&format!("Nothing to remove: {dir} is not there."));
        return Ok(());
    }

    let (config, error) = describe_config(config_dir);
    let uploads = list_states(config_dir)?;
    let restores = list_restores(config_dir)?;
    let stranded = stranded_partials(&restores);
    let foreign = foreign_entries(config_dir);
    let chat = match stored_settings(&config).get("chat") {
        None | Some(Value::Null) => None,
        Some(chat) => Some(value_string(chat)),
    };

    deps.log("This removes everything telstore keeps on this machine.");
    deps.log("");
    deps.log(&row("Directory", &dir));
    deps.log(&row("Session", session_line(&config, error.is_some())));
    if let Some(chat) = &chat {
        deps.log(&row("Destination", &describe_chat(chat)));
    }
    deps.log(&row(
        "Unfinished",
        &unfinished_count(uploads.len(), restores.len()),
    ));
    if !foreign.is_empty() {
        deps.log(&row("Also there", &foreign.join(", ")));
    }

    // An upload record is what lets a second run keep the same id and skip the chunks already
    // sent, so the ids are said out loud while someone can read them. A restore record costs
    // nothing to lose — the .partial resumes without it.
    if !uploads.is_empty() {
        let id = |listed: &Listed| template(listed.record.get("id"));
        let width = uploads
            .iter()
            .map(|listed| len16(&id(listed)))
            .max()
            .unwrap_or(0);

        deps.log("");
        deps.log(
            "These uploads have not finished. Their records are the only thing that lets a second",
        );
        deps.log("run carry on: without them the same file goes up again as a new backup, and the chunks");
        deps.log("already sent stay in the chat under these ids and nothing else:");
        deps.log("");
        for listed in &uploads {
            deps.log(&format!(
                "  {}  {}",
                pad_end(&id(listed), width),
                describe_record_source(&listed.record)
            ));
        }

        let streams: Vec<&Listed> = uploads
            .iter()
            .filter(|l| l.record.get("kind").and_then(Value::as_str) == Some("stream"))
            .collect();

        if !streams.is_empty() {
            deps.log("");
            deps.log("The ones marked as a command's output cannot be carried on at all: those bytes have");
            deps.log("gone past, and a second run cuts them differently. Their records are the only list of");
            deps.log("the chunks those runs left in the chat, and nothing replaces them — so this is the");
            deps.log("last chance to copy the commands that remove those chunks:");
            deps.log("");

            for listed in streams {
                match remove_command(&listed.record) {
                    None => {
                        deps.log(&format!("  {}", id(listed)));
                        deps.log("    this record does not say which chat its chunks went to, so there is no");
                        deps.log("    command that could reach them");
                    }
                    Some(command) => deps.log(&format!("  {command}")),
                }
            }
        }
    }

    deps.log("");
    deps.log("Nothing on Telegram is touched: every backup stays where it is.");

    if !options.yes {
        if !deps.interactive {
            bail!(
                "Nothing was removed: there is no terminal to confirm in. Run again with --yes to remove {dir} \
                 without being asked."
            );
        }

        deps.log("");

        if !(deps.confirm)(&format!("This cannot be undone. Remove {dir}? [y/N] "))? {
            bail!("Cancelled on request.");
        }
    }

    match std::fs::remove_dir_all(config_dir) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        // A walk that fails halfway leaves some of it gone; that is not a success.
        Err(err) => bail!(
            "Could not remove {dir}: {err}. Some of it may already be gone — run \"telstore down\" again once \
             the permissions allow it."
        ),
    }

    deps.log("");
    deps.log(&format!("Done. Removed {dir}."));

    if truthy(config.get("session")) || truthy(config.get("sealed")) || error.is_some() {
        deps.log(
            "Note: this only deletes the local copy — the session is still alive on Telegram's side. To revoke \
             access for good, open Telegram → Settings → Devices (Active sessions) and terminate that session.",
        );
    }

    if truthy(config.get("apiId")) || truthy(config.get("apiHash")) || truthy(config.get("sealed"))
    {
        deps.log(
            "api_id and api_hash are gone too, which logout would have kept: the next \"telstore login\" asks \
             for them again (my.telegram.org).",
        );
    }

    deps.log(&match &chat {
        None => {
            "Your backups are still on Telegram. Log in again and \"telstore list\" finds them."
                .to_string()
        }
        Some(chat) => format!(
            "Your backups are still in {} — log in again and \"telstore list\" finds them.",
            describe_chat(chat)
        ),
    });

    // The .partial is the user's data and is left alone. It still resumes, but the record that
    // listed it is gone, so this is the last time anything will mention it.
    for (partial, record) in stranded {
        let chat_flag = if truthy(record.get("chat")) {
            format!(" --chat {}", shell_arg(&template(record.get("chat"))))
        } else {
            String::new()
        };

        deps.log("");
        deps.log(&format!(
            "{partial} is a half-finished restore of {}, and is left where it is.",
            template(record.get("id"))
        ));
        deps.log("It still resumes — log in again and run it from anywhere:");
        deps.log(&format!(
            "  telstore restore {} --out {}{chat_flag}",
            shell_arg(&template(record.get("id"))),
            shell_arg(&template(record.get("target")))
        ));
        deps.log("Nothing else will remind you: the record that listed it went with the rest.");
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::test_deps;
    use crate::config::save_config;
    use crate::fake::FakeTelegram;
    use crate::state::{restore_key, save_restore, save_state, state_key, stream_key};
    use serde_json::json;
    use std::path::PathBuf;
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

    fn logged_in(dir: &Path, chat: &str) {
        save_config(
            &obj(json!({"session": "s", "apiId": 1, "apiHash": "h", "settings": {"chat": chat}})),
            dir,
        )
        .unwrap();
    }

    fn an_upload(dir: &Path, id: &str, file: &str) {
        let state = obj(
            json!({"id": id, "path": file, "size": 10, "chunkSize": 10, "chat": "me", "done": {}}),
        );
        save_state(&state_key(file, 10, 20.0), &state, dir).unwrap();
    }

    fn a_stream(dir: &Path, id: &str, extra: Value) {
        let mut state = obj(
            json!({"v": 1, "kind": "stream", "id": id, "name": "db.sql", "chat": "me", "chunkSize": 10, "done": {}}),
        );
        for (k, v) in obj(extra) {
            if v == json!("__remove__") {
                state.remove(&k);
            } else {
                state.insert(k, v);
            }
        }
        save_state(&stream_key(id), &state, dir).unwrap();
    }

    fn a_restore(dir: &Path, id: &str, target: &str) {
        let record =
            json!({"id": id, "target": target, "chat": "me", "size": 10, "chunks": 1, "done": 0});
        save_restore(&restore_key(id, target), &record, dir).unwrap();
    }

    fn yes() -> Options {
        Options {
            yes: true,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn refuses_without_a_yes_and_removes_nothing() {
        let dir = temp_dir("down");
        logged_in(&dir, "@my_backups");
        an_upload(&dir, "telstore-20260905-7f3a91", "/tmp/data.tar");

        // No terminal and no --yes.
        let (deps, _) = test_deps(dir.clone(), FakeTelegram::new().client(), vec![]);
        let err = run_down(&[], &Options::default(), &deps)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("Nothing was removed: there is no terminal to confirm in."),
            "{err}"
        );
        assert!(dir.exists());

        // A terminal, and a no.
        let (mut deps, captured) =
            test_deps(dir.clone(), FakeTelegram::new().client(), vec!["n".into()]);
        deps.interactive = true;
        let err = run_down(&[], &Options::default(), &deps)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(err, "Cancelled on request.");
        assert!(dir.exists());
        let text = captured.out();
        assert!(text.contains("  Directory    "), "{text}");
        assert!(text.contains("  Unfinished   1 upload"), "{text}");
        assert!(
            text.contains("telstore-20260905-7f3a91  /tmp/data.tar"),
            "{text}"
        );

        // An argument is refused before anything else.
        let (deps, _) = test_deps(dir.clone(), FakeTelegram::new().client(), vec![]);
        let err = run_down(&["telstore-1".into()], &yes(), &deps)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("down takes no arguments, but got \"telstore-1\"."),
            "{err}"
        );
        assert!(dir.exists());
    }

    #[tokio::test]
    async fn removes_everything_with_yes_and_says_what_is_left() {
        let dir = temp_dir("down");
        logged_in(&dir, "@my_backups");
        an_upload(&dir, "telstore-20260905-7f3a91", "/tmp/data.tar");
        a_stream(&dir, "telstore-20260909-c0ffee", json!({"chat": "my chat"}));
        a_stream(
            &dir,
            "telstore-1",
            json!({"chat": "__remove__", "name": "   "}),
        );
        std::fs::write(dir.join("notes.txt"), "mine").unwrap();
        std::fs::create_dir_all(dir.join("tmp")).unwrap();
        let out = temp_dir("down-target");
        let target = display(&out.join("photos.zip"));
        std::fs::write(format!("{target}.partial"), "x").unwrap();
        a_restore(&dir, "telstore-20260901-9de447", &target);

        let fake = FakeTelegram::new();
        let (deps, captured) = test_deps(dir.clone(), fake.client(), vec![]);
        run_down(&[], &yes(), &deps).await.unwrap();

        assert!(!dir.exists());
        assert!(fake.calls().is_empty());
        assert!(std::path::Path::new(&format!("{target}.partial")).exists());
        let text = captured.out();
        assert!(
            text.contains("  Unfinished   3 uploads, 1 restore"),
            "{text}"
        );
        assert!(text.contains("  Also there   notes.txt\n"), "{text}");
        assert!(
            text.contains("telstore-20260909-c0ffee  db.sql (a command's output)"),
            "{text}"
        );
        assert!(
            text.contains(
                "telstore-1                a record that does not say what it was backing up"
            ),
            "{text}"
        );
        assert!(
            text.contains("  telstore delete telstore-20260909-c0ffee --chat 'my chat'\n"),
            "{text}"
        );
        assert!(
            text.contains("  telstore-1\n    this record does not say which chat"),
            "{text}"
        );
        assert!(
            text.contains(&format!("Done. Removed {}.", display(&dir))),
            "{text}"
        );
        assert!(text.contains("Settings → Devices"), "{text}");
        assert!(text.contains("api_id and api_hash are gone too"), "{text}");
        assert!(
            text.contains("Your backups are still in https://web.telegram.org/k/#@my_backups"),
            "{text}"
        );
        assert!(
            text.contains(&format!(
                "  telstore restore telstore-20260901-9de447 --out {target} --chat me\n"
            )),
            "{text}"
        );
        assert!(!text.contains("undefined"), "{text}");
    }

    #[tokio::test]
    async fn works_on_a_corrupt_config_and_on_nothing() {
        let dir = temp_dir("down");
        std::fs::write(dir.join("config.json"), "{ nope").unwrap();
        let (deps, captured) = test_deps(dir.clone(), FakeTelegram::new().client(), vec![]);
        run_down(&[], &yes(), &deps).await.unwrap();
        assert!(!dir.exists());
        let text = captured.out();
        assert!(
            text.contains("cannot be read — whatever is in that file"),
            "{text}"
        );
        assert!(!text.contains("Corrupt config file"), "{text}");

        let (deps, captured) = test_deps(dir.clone(), FakeTelegram::new().client(), vec![]);
        run_down(&[], &Options::default(), &deps).await.unwrap();
        assert_eq!(
            captured.out(),
            format!("Nothing to remove: {} is not there.\n", display(&dir))
        );
    }

    #[tokio::test]
    async fn refuses_a_home_directory_or_a_root() {
        let (deps, _) = test_deps(PathBuf::from("/"), FakeTelegram::new().client(), vec![]);
        let err = run_down(&[], &yes(), &deps).await.unwrap_err().to_string();
        assert!(err.contains("refuses to remove /"), "{err}");
    }
}
