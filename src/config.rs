//! `~/.telstore/config.json`: the session and api credentials at the top level (or one
//! `sealed` blob after `login --token`), everything `config` manages under `settings`.
//!
//! The file is hand-editable, so it is believed only after it has been checked.

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use serde_json::{Map, Value};

use crate::js::describe_kind;

const FILE_NAME: &str = "config.json";

pub type Config = Map<String, Value>;

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .filter(|h| !h.is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_default()
}

pub fn default_config_dir() -> PathBuf {
    home_dir().join(".telstore")
}

pub fn config_file(dir: &Path) -> PathBuf {
    dir.join(FILE_NAME)
}

pub fn display(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

pub fn check_config_shape(raw: Value, file: &str) -> Result<Config> {
    let Value::Object(map) = raw else {
        bail!(
            "Corrupt config file: {file} holds {}, not a group of settings.",
            describe_kind(Some(&raw))
        );
    };

    if let Some(settings) = map.get("settings")
        && !settings.is_object()
    {
        bail!(
            "\"settings\" in {file} holds {}, not a group of settings. telstore will not guess what was \
             meant — fix that entry, or remove it to fall back to the defaults.",
            describe_kind(Some(settings))
        );
    }

    if let Some(sealed) = map.get("sealed")
        && !sealed.is_string()
    {
        bail!(
            "\"sealed\" in {file} holds {}, not a sealed session. Log in again with \"telstore login --token\", \
             or remove that entry and log in with a phone number.",
            describe_kind(Some(sealed))
        );
    }

    if map.contains_key("sealed") && (map.contains_key("session") || map.contains_key("apiHash")) {
        bail!(
            "{file} holds both a sealed session and a plain one. telstore will not guess which account was \
             meant — delete the file and log in again."
        );
    }

    Ok(map)
}

pub fn load_config(dir: &Path) -> Result<Config> {
    let file = config_file(dir);

    let raw = match std::fs::read(&file) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(err) => return Err(err.into()),
    };

    let parsed: Value = match serde_json::from_slice(&raw) {
        Ok(v) => v,
        Err(err) => bail!(
            "Corrupt config file: {} is not valid JSON ({err}). Fix the syntax to keep your session, or \
             delete the file and run \"telstore login\" again.",
            display(&file)
        ),
    };

    check_config_shape(parsed, &display(&file))
}

/// Write beside the target, then rename, which is atomic on the same filesystem. The
/// directory is private and the file is mode 600: it holds a Telegram session.
pub fn write_json_atomic(file: &Path, value: &Value) -> Result<()> {
    if let Some(dir) = file.parent() {
        create_private_dir(dir)?;
    }

    let mut tmp = file.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);

    write_private(&tmp, crate::js::pretty(value).as_bytes())?;
    std::fs::rename(&tmp, file)?;
    Ok(())
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

fn write_private(file: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut handle = options.open(file)?;
    handle.write_all(bytes)?;
    Ok(())
}

pub fn save_config(config: &Config, dir: &Path) -> Result<()> {
    write_json_atomic(&config_file(dir), &Value::Object(config.clone()))
}

/// Both shapes go, because they are the same thing written two ways.
pub fn clear_session(dir: &Path) -> Result<()> {
    let mut config = load_config(dir)?;
    config.shift_remove("session");
    config.shift_remove("sealed");
    save_config(&config, dir)
}

/// The stored settings, or an empty group.
pub fn stored_settings(config: &Config) -> Map<String, Value> {
    match config.get("settings") {
        Some(Value::Object(map)) => map.clone(),
        _ => Map::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn refuses_bad_shapes() {
        assert!(
            check_config_shape(json!([1]), "f")
                .unwrap_err()
                .to_string()
                .contains("holds a list")
        );
        assert!(
            check_config_shape(json!({"settings": 3}), "f")
                .unwrap_err()
                .to_string()
                .contains("holds number")
        );
        assert!(check_config_shape(json!({"sealed": "x", "session": "y"}), "f").is_err());
        assert!(check_config_shape(json!({"sealed": 1}), "f").is_err());
        assert!(check_config_shape(json!({"apiId": 1}), "f").is_ok());
    }
}
