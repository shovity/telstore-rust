//! config: lists every setting with where its value came from, prints one, sets one, or drops
//! one with --unset. Credentials are login's business and are never shown or set here.

use anyhow::{Error, Result, anyhow, bail};
use serde_json::Value;

use crate::cli::Options;
use crate::commands::Deps;
use crate::config::{Config, config_file, display, load_config, save_config, stored_settings};
use crate::js::{len16, pad_end};
use crate::settings::{
    Overrides, SETTING_KEYS, SettingValue, Settings, Source, canonical_key, describe_setting,
    format_setting, is_managed_by_login, parse_setting, resolve_settings, to_json,
};

const GAP: &str = "  ";

fn unknown_key(name: &str) -> Error {
    if is_managed_by_login(name) {
        return anyhow!(
            "\"{name}\" is managed by \"telstore login\", not by config. Settings you can change: {}.",
            SETTING_KEYS.join(", ")
        );
    }

    anyhow!(
        "Unknown setting: \"{name}\". Settings are: {}.",
        SETTING_KEYS.join(", ")
    )
}

/// Every setting, resolved, with where it came from: a stored value and a built-in default look
/// identical once resolved, and the difference is the question this command answers.
fn list_lines(settings: &Settings, stored: &serde_json::Map<String, Value>) -> Result<Vec<String>> {
    let mut rows = Vec::new();
    for key in SETTING_KEYS {
        let value = settings.value(key);

        // chat has no default, so "(default)" beside it would name a fallback that does not exist.
        if *value == SettingValue::Chat(None) {
            rows.push([key.to_string(), "not set".into(), String::new()]);
            continue;
        }

        let note = describe_setting(key, value)
            .map(|d| format!(" ({d})"))
            .unwrap_or_default();
        let source = if settings.source(key)? == Source::Settings {
            ""
        } else {
            "(default)"
        };
        rows.push([
            key.to_string(),
            format!("{}{note}", format_setting(value)),
            source.into(),
        ]);
    }

    // Keys telstore does not know stay in the file, but are shown so a typo is visible.
    let strays: Vec<&str> = stored
        .keys()
        .map(String::as_str)
        .filter(|k| !SETTING_KEYS.contains(k))
        .collect();

    let width = |i: usize| rows.iter().map(|row| len16(&row[i])).max().unwrap_or(0);
    let widths = [width(0), width(1)];
    let mut lines: Vec<String> = rows
        .iter()
        .map(|row| {
            format!(
                "{}{GAP}{}{GAP}{}",
                pad_end(&row[0], widths[0]),
                pad_end(&row[1], widths[1]),
                row[2]
            )
            .trim_end()
            .to_string()
        })
        .collect();

    if !strays.is_empty() {
        lines.push(String::new());
        lines.push(format!(
            "Ignored, telstore does not know these: {}. Remove one with: telstore config <name> --unset",
            strays.join(", ")
        ));
    }

    Ok(lines)
}

fn with_settings(config: &Config, settings: serde_json::Map<String, Value>) -> Config {
    let mut next = config.clone();
    next.insert("settings".into(), Value::Object(settings));
    next
}

pub async fn run_config(args: &[String], options: &Options, deps: &Deps) -> Result<()> {
    let name = args.first();
    let value = args.get(1);

    if args.len() > 2 {
        bail!(
            "Too many arguments: a setting takes one value, but got {}. Did you mean: telstore config {} \"{}\"",
            args.len(),
            args[0],
            args[1..].join(" ")
        );
    }

    // Both would otherwise be obeyed halfway and reported as a success.
    if options.unset && name.is_none() {
        bail!("--unset needs the setting to drop. Try: telstore config chat --unset");
    }

    if options.unset
        && let (Some(name), Some(value)) = (name, value)
    {
        bail!(
            "--unset takes no value, but \"{value}\" was given. Use \"telstore config {name} --unset\" to drop it, \
             or \"telstore config {name} {value}\" to set it."
        );
    }

    let file = display(&config_file(&deps.config_dir));
    let config = load_config(&deps.config_dir)?;
    let stored = stored_settings(&config);

    let Some(name) = name else {
        let settings = resolve_settings(&Overrides::default(), &config, &file)?;
        for line in list_lines(&settings, &stored)? {
            deps.log(&line);
        }
        return Ok(());
    };

    let key = canonical_key(name);

    // --unset reaches keys the registry does not know too: it is the only way to remove a
    // stray without opening the file that also holds the session.
    if options.unset {
        if key.is_none() && !stored.contains_key(name.as_str()) {
            return Err(unknown_key(name));
        }

        let target = key.map(str::to_string).unwrap_or_else(|| name.clone());
        let mut next = stored.clone();
        next.shift_remove(&target);

        save_config(&with_settings(&config, next), &deps.config_dir)?;
        deps.log(&format!("{target} unset."));
        return Ok(());
    }

    let Some(key) = key else {
        return Err(unknown_key(name));
    };

    let Some(value) = value else {
        // The bare value, so a script can read it; chat has no default and prints nothing.
        let settings = resolve_settings(&Overrides::default(), &config, &file)?;
        let resolved = settings.value(key);
        if *resolved != SettingValue::Chat(None) {
            deps.log(&format_setting(resolved));
        }
        return Ok(());
    };

    // Parsed before writing: an unusable value must never reach the file.
    let parsed = parse_setting(key, &Value::String(value.clone()), key)?;

    let mut next = stored;
    next.insert(key.to_string(), to_json(&parsed));
    save_config(&with_settings(&config, next), &deps.config_dir)?;

    deps.log(&format!("{key} = {}", format_setting(&parsed)));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{Captured, test_deps};
    use crate::fake::FakeTelegram;
    use serde_json::json;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir() -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("telstore-config-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    async fn run(dir: &Path, args: &[&str], unset: bool) -> (Result<()>, Captured) {
        let (deps, captured) = test_deps(dir.to_path_buf(), FakeTelegram::new().client(), vec![]);
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let options = Options {
            unset,
            ..Default::default()
        };
        (run_config(&args, &options, &deps).await, captured)
    }

    fn save(dir: &Path, value: Value) {
        let Value::Object(map) = value else {
            unreachable!()
        };
        save_config(&map, dir).unwrap();
    }

    fn settings_of(dir: &Path) -> Value {
        load_config(dir)
            .unwrap()
            .get("settings")
            .cloned()
            .unwrap_or(Value::Null)
    }

    #[tokio::test]
    async fn lists_every_setting_with_its_source_and_no_credential() {
        let dir = temp_dir();
        save(
            &dir,
            json!({"session": "secret-session", "apiHash": "secret-hash", "settings": {"chat": "@store", "chunkSize": 524288000, "chukSize": "5"}}),
        );
        let (result, captured) = run(&dir, &[], false).await;
        result.unwrap();
        let text = captured.out();
        assert!(text.contains("chat                 @store\n"), "{text}");
        assert!(
            text.contains("chunkSize            524288000 (500.0 MB)\n"),
            "{text}"
        );
        assert!(
            text.contains("uploadConcurrency    32                    (default)\n"),
            "{text}"
        );
        assert!(
            text.contains("limit                20                    (default)\n"),
            "{text}"
        );
        assert!(
            text.contains("Ignored, telstore does not know these: chukSize."),
            "{text}"
        );
        assert!(
            !text.contains("secret") && !text.contains("session") && !text.contains("apiHash"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn set_get_unset_round_trip() {
        let dir = temp_dir();
        let (_, captured) = run(&dir, &["chat"], false).await;
        assert_eq!(captured.out(), "");
        let (_, captured) = run(&dir, &["limit"], false).await;
        assert_eq!(captured.out(), "20\n");

        let (result, captured) = run(&dir, &["chat", "@my_backups"], false).await;
        result.unwrap();
        assert_eq!(captured.out(), "chat = @my_backups\n");
        assert_eq!(settings_of(&dir), json!({"chat": "@my_backups"}));

        // A channel id is stored as the number it is.
        run(&dir, &["chat", "-1001234567890"], false)
            .await
            .0
            .unwrap();
        assert_eq!(settings_of(&dir), json!({"chat": -1001234567890i64}));
        let (_, captured) = run(&dir, &["chat"], false).await;
        assert_eq!(captured.out(), "-1001234567890\n");

        // The flag spelling is canonicalised, and a chunk size reads back as typed-in bytes.
        run(&dir, &["chunk-size", "1800MB"], false).await.0.unwrap();
        let (_, captured) = run(&dir, &["chunkSize"], false).await;
        assert_eq!(captured.out(), format!("{}\n", 1800u64 * 1024 * 1024));

        let (result, captured) = run(&dir, &["chat"], true).await;
        result.unwrap();
        assert_eq!(captured.out(), "chat unset.\n");
        assert_eq!(
            settings_of(&dir),
            json!({"chunkSize": 1800u64 * 1024 * 1024})
        );

        // Unsetting what was never set is not a failure, and a stray can be removed.
        run(&dir, &["limit"], true).await.0.unwrap();
        save(
            &dir,
            json!({"session": "s", "settings": {"chat": "me", "chukSize": "500MB"}}),
        );
        run(&dir, &["chukSize"], true).await.0.unwrap();
        assert_eq!(settings_of(&dir), json!({"chat": "me"}));
        assert_eq!(load_config(&dir).unwrap()["session"], "s");
    }

    #[tokio::test]
    async fn refusals_write_nothing() {
        let dir = temp_dir();
        save(&dir, json!({"settings": {"chunkSize": 400}}));

        let err = run(&dir, &["chunkSize", "9GB"], false)
            .await
            .0
            .unwrap_err()
            .to_string();
        assert!(err.contains("1950MB"), "{err}");
        let err = run(&dir, &["uploadConcurrency", "0"], false)
            .await
            .0
            .unwrap_err()
            .to_string();
        assert!(err.contains("1 to 64"), "{err}");
        let err = run(&dir, &["chat", "  "], false)
            .await
            .0
            .unwrap_err()
            .to_string();
        assert!(err.contains("must not be empty"), "{err}");
        assert_eq!(settings_of(&dir), json!({"chunkSize": 400}));

        let err = run(&dir, &["nonsense", "x"], false)
            .await
            .0
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "Unknown setting: \"nonsense\". Settings are: chat, chunkSize, uploadConcurrency, downloadConcurrency, limit, verbose."
        );
        let err = run(&dir, &["session", "x"], false)
            .await
            .0
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("\"session\" is managed by \"telstore login\", not by config."),
            "{err}"
        );
        let err = run(&dir, &["nonsense"], true)
            .await
            .0
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("Unknown setting: \"nonsense\"."), "{err}");
        let err = run(&dir, &["chat", "me"], true)
            .await
            .0
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("--unset takes no value, but \"me\" was given."),
            "{err}"
        );
        let err = run(&dir, &[], true).await.0.unwrap_err().to_string();
        assert!(
            err.starts_with("--unset needs the setting to drop."),
            "{err}"
        );

        let fresh = temp_dir();
        let err = run(&fresh, &["chat", "-100123", "--verbose"], false)
            .await
            .0
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "Too many arguments: a setting takes one value, but got 3. Did you mean: telstore config chat \"-100123 --verbose\""
        );
        assert!(!fresh.join("config.json").exists());
    }
}
