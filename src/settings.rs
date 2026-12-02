//! Every setting telstore has, where its value comes from, and the one parser a flag and a
//! stored value both go through. Precedence is flag, then the stored setting, then the
//! built-in default.

use anyhow::{Result, bail};
use serde_json::{Map, Value};

use crate::chunking::{
    DEFAULT_CHUNK_SIZE, DEFAULT_DOWNLOAD_CONCURRENCY, DEFAULT_UPLOAD_CONCURRENCY, MAX_CONCURRENCY,
    parse_size,
};
use crate::config::Config;
use crate::js::{js_trim, quote, stringify, value_string};
use crate::progress::bytes;

pub const DEFAULT_LIMIT: u64 = 20;

pub const SETTING_KEYS: [&str; 6] = [
    "chat",
    "chunkSize",
    "uploadConcurrency",
    "downloadConcurrency",
    "limit",
    "verbose",
];

const MANAGED_BY_LOGIN: [&str; 3] = ["session", "apiId", "apiHash"];

pub fn flag_of(key: &str) -> &'static str {
    match key {
        "chat" => "chat",
        "chunkSize" => "chunk-size",
        "uploadConcurrency" => "upload-concurrency",
        "downloadConcurrency" => "download-concurrency",
        "limit" => "limit",
        "verbose" => "verbose",
        _ => "",
    }
}

/// `Number(text)` for the strings a person types.
pub fn js_number(text: &str) -> f64 {
    let t = js_trim(text);
    if t.is_empty() {
        return 0.0;
    }
    let (sign, body) = match t.strip_prefix('-') {
        Some(rest) => (-1.0, rest),
        None => (1.0, t.strip_prefix('+').unwrap_or(t)),
    };
    if body == "Infinity" {
        return sign * f64::INFINITY;
    }
    let lower = body.to_ascii_lowercase();
    for (prefix, radix) in [("0x", 16), ("0o", 8), ("0b", 2)] {
        if let Some(digits) = lower.strip_prefix(prefix) {
            if t.starts_with(['-', '+']) {
                return f64::NAN;
            }
            return u128::from_str_radix(digits, radix)
                .map(|n| n as f64)
                .unwrap_or(f64::NAN);
        }
    }
    if !body
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '+' | '-'))
        || body.is_empty()
    {
        return f64::NAN;
    }
    body.parse::<f64>().map(|n| sign * n).unwrap_or(f64::NAN)
}

/// A value as it reached a parser: what a flag carried, or what the config file holds.
fn raw_text(raw: &Value) -> String {
    value_string(raw)
}

fn whole_number(
    raw: &Value,
    where_: &str,
    minimum: f64,
    maximum: Option<f64>,
    explanation: &str,
) -> Result<u64> {
    if !raw.is_string() && !raw.is_number() {
        bail!("Invalid {where_}: {}. {explanation}", stringify(Some(raw)));
    }

    let value = js_number(&raw_text(raw));

    if !value.is_finite()
        || value != value.trunc()
        || value < minimum
        || maximum.is_some_and(|m| value > m)
    {
        bail!("Invalid {where_}: \"{}\". {explanation}", raw_text(raw));
    }

    Ok(value as u64)
}

#[derive(Debug, Clone, PartialEq)]
pub enum SettingValue {
    Chat(Option<String>),
    Bytes(u64),
    Count(u64),
    Flag(bool),
}

pub fn default_of(key: &str) -> SettingValue {
    match key {
        "chat" => SettingValue::Chat(None),
        "chunkSize" => SettingValue::Bytes(DEFAULT_CHUNK_SIZE),
        "uploadConcurrency" => SettingValue::Count(DEFAULT_UPLOAD_CONCURRENCY),
        "downloadConcurrency" => SettingValue::Count(DEFAULT_DOWNLOAD_CONCURRENCY),
        "limit" => SettingValue::Count(DEFAULT_LIMIT),
        _ => SettingValue::Flag(false),
    }
}

/// The parser both a flag and a stored value go through.
pub fn parse_setting(key: &str, raw: &Value, where_: &str) -> Result<SettingValue> {
    match key {
        "chat" => {
            let usable = raw.is_string() || raw.as_f64().is_some_and(|n| n == n.trunc() && n.is_finite());
            if !usable {
                bail!(
                    "Invalid {where_}: {}. A destination is @username, -100123..., or me.",
                    stringify(Some(raw))
                );
            }
            Ok(SettingValue::Chat(Some(crate::text::normalize_chat_target(&raw_text(raw))?)))
        }
        "chunkSize" => {
            if !raw.is_string() && !raw.is_number() {
                bail!("Invalid {where_}: {}. Valid examples: 1800MB, 1.8GB, 524288.", stringify(Some(raw)));
            }
            match parse_size(&raw_text(raw)) {
                Ok(n) => Ok(SettingValue::Bytes(n)),
                Err(err) => bail!("Invalid {where_}: \"{}\". {err}", raw_text(raw)),
            }
        }
        "uploadConcurrency" => whole_number(
            raw,
            where_,
            1.0,
            Some(MAX_CONCURRENCY as f64),
            &format!(
                "Must be an integer from 1 to {MAX_CONCURRENCY} — each slot holds a 512KB part in RAM \
                 and Telegram answers with FLOOD_WAIT if too many requests go out at once."
            ),
        )
        .map(SettingValue::Count),
        "downloadConcurrency" => whole_number(
            raw,
            where_,
            1.0,
            Some(MAX_CONCURRENCY as f64),
            &format!(
                "Must be an integer from 1 to {MAX_CONCURRENCY} — each slot runs its own download \
                 stream, and Telegram answers with FLOOD_WAIT if too many requests go out at once."
            ),
        )
        .map(SettingValue::Count),
        "limit" => whole_number(raw, where_, 1.0, None, "Must be a whole number of backups, 1 or more.")
            .map(SettingValue::Count),
        "verbose" => {
            if let Value::Bool(b) = raw {
                return Ok(SettingValue::Flag(*b));
            }
            match js_trim(&raw_text(raw)).to_lowercase().as_str() {
                "true" => Ok(SettingValue::Flag(true)),
                "false" => Ok(SettingValue::Flag(false)),
                _ => bail!("Invalid {where_}: {}. Must be true or false.", stringify(Some(raw))),
            }
        }
        _ => bail!("Unknown setting: {key}. Known settings: {}.", SETTING_KEYS.join(", ")),
    }
}

/// How a value is written back out. It must round-trip: chunkSize prints bytes, not "1.8 GB".
pub fn format_setting(value: &SettingValue) -> String {
    match value {
        SettingValue::Chat(Some(chat)) => chat.clone(),
        SettingValue::Chat(None) => "null".into(),
        SettingValue::Bytes(n) | SettingValue::Count(n) => n.to_string(),
        SettingValue::Flag(b) => b.to_string(),
    }
}

/// The pretty form beside the stored one, where there is one.
pub fn describe_setting(key: &str, value: &SettingValue) -> Option<String> {
    match (key, value) {
        ("chunkSize", SettingValue::Bytes(n)) => Some(bytes(*n)),
        _ => None,
    }
}

/// The value as it goes into config.json. A numeric chat is a number there, as the original
/// wrote it.
pub fn to_json(value: &SettingValue) -> Value {
    match value {
        SettingValue::Chat(Some(chat)) => {
            if crate::text::is_numeric_target(chat)
                && let Ok(n) = chat.parse::<i64>()
                && n.abs() <= crate::js::MAX_SAFE_INTEGER
            {
                return Value::from(n);
            }
            Value::from(chat.clone())
        }
        SettingValue::Chat(None) => Value::Null,
        SettingValue::Bytes(n) | SettingValue::Count(n) => Value::from(*n),
        SettingValue::Flag(b) => Value::from(*b),
    }
}

/// Accept the flag spelling as a way in, canonicalise on the way to disk.
pub fn canonical_key(input: &str) -> Option<&'static str> {
    let wanted = js_trim(input).to_lowercase();
    SETTING_KEYS
        .iter()
        .copied()
        .find(|key| key.to_lowercase() == wanted || flag_of(key) == wanted)
}

pub fn is_managed_by_login(input: &str) -> bool {
    MANAGED_BY_LOGIN.contains(&js_trim(input))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Flag,
    Settings,
    Default,
}

/// Flag values for one run, keyed by setting.
#[derive(Debug, Clone, Default)]
pub struct Overrides {
    pub chat: Option<String>,
    pub chunk_size: Option<String>,
    pub upload_concurrency: Option<String>,
    pub download_concurrency: Option<String>,
    pub limit: Option<String>,
    pub verbose: bool,
}

impl Overrides {
    fn flag(&self, key: &str) -> Option<Value> {
        match key {
            "chat" => self.chat.clone().map(Value::from),
            "chunkSize" => self.chunk_size.clone().map(Value::from),
            "uploadConcurrency" => self.upload_concurrency.clone().map(Value::from),
            "downloadConcurrency" => self.download_concurrency.clone().map(Value::from),
            "limit" => self.limit.clone().map(Value::from),
            "verbose" => self.verbose.then_some(Value::Bool(true)),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub chat: Option<String>,
    pub chunk_size: u64,
    pub upload_concurrency: u64,
    pub download_concurrency: u64,
    pub limit: u64,
    pub verbose: bool,
    values: Vec<(&'static str, SettingValue, Source)>,
}

impl Settings {
    pub fn value(&self, key: &str) -> &SettingValue {
        &self
            .values
            .iter()
            .find(|(k, _, _)| *k == key)
            .expect("known setting")
            .1
    }

    /// Throws rather than guessing for a typo: a misspelt key at the chunk-size call site
    /// would turn "refuse to resume at a different size" into "resume at a different size".
    pub fn source(&self, key: &str) -> Result<Source> {
        match self.values.iter().find(|(k, _, _)| *k == key) {
            Some((_, _, source)) => Ok(*source),
            None => bail!(
                "Unknown setting: {key}. Known settings: {}.",
                SETTING_KEYS.join(", ")
            ),
        }
    }
}

fn origin(key: &str, from: Source, file: &str) -> String {
    if from == Source::Flag {
        format!("--{}", flag_of(key))
    } else {
        format!("{key} in {file}")
    }
}

pub fn resolve_settings(options: &Overrides, config: &Config, file: &str) -> Result<Settings> {
    let stored: Map<String, Value> = crate::config::stored_settings(config);
    let mut values = Vec::new();

    for key in SETTING_KEYS {
        let (value, source) = if let Some(flag) = options.flag(key) {
            (
                parse_setting(key, &flag, &origin(key, Source::Flag, file))?,
                Source::Flag,
            )
        } else if let Some(raw) = stored.get(key) {
            (
                parse_setting(key, raw, &origin(key, Source::Settings, file))?,
                Source::Settings,
            )
        } else {
            (default_of(key), Source::Default)
        };
        values.push((key, value, source));
    }

    let get = |key: &str| values.iter().find(|(k, _, _)| *k == key).unwrap().1.clone();
    let count = |key: &str| match get(key) {
        SettingValue::Bytes(n) | SettingValue::Count(n) => n,
        _ => 0,
    };

    Ok(Settings {
        chat: match get("chat") {
            SettingValue::Chat(c) => c,
            _ => None,
        },
        chunk_size: count("chunkSize"),
        upload_concurrency: count("uploadConcurrency"),
        download_concurrency: count("downloadConcurrency"),
        limit: count("limit"),
        verbose: matches!(get("verbose"), SettingValue::Flag(true)),
        values,
    })
}

pub fn require_chat(settings: &Settings) -> Result<String> {
    match &settings.chat {
        Some(chat) => Ok(chat.clone()),
        None => bail!(
            "No destination set — run \"telstore config chat @my_backups\" to set one (\"config chat me\" for \
             Saved Messages), or pass --chat to choose one for this run."
        ),
    }
}

/// The snapshot of somebody's settings a session token carries. Keys telstore does not know
/// are left behind rather than carried along.
pub fn known_settings(stored: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for key in SETTING_KEYS {
        if let Some(value) = stored.get(key) {
            out.insert(key.to_string(), value.clone());
        }
    }
    out
}

pub fn quoted(text: &str) -> String {
    quote(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn precedence_and_sources() {
        let config: Config =
            serde_json::from_value(json!({"settings": {"chunkSize": "500MB", "chat": -100123}}))
                .unwrap();
        let flags = Overrides {
            limit: Some("5".into()),
            ..Default::default()
        };
        let s = resolve_settings(&flags, &config, "cfg").unwrap();
        assert_eq!(s.chunk_size, 500 * 1024 * 1024);
        assert_eq!(s.chat.as_deref(), Some("-100123"));
        assert_eq!(s.limit, 5);
        assert_eq!(s.source("limit").unwrap(), Source::Flag);
        assert_eq!(s.source("chunkSize").unwrap(), Source::Settings);
        assert_eq!(s.source("verbose").unwrap(), Source::Default);
        assert!(s.source("chunksize").is_err());
    }

    #[test]
    fn bad_values_name_their_origin() {
        let config: Config = serde_json::from_value(json!({"settings": {"limit": 0}})).unwrap();
        let err = resolve_settings(&Overrides::default(), &config, "cfg")
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "Invalid limit in cfg: \"0\". Must be a whole number of backups, 1 or more."
        );
        let flags = Overrides {
            upload_concurrency: Some("65".into()),
            ..Default::default()
        };
        let err = resolve_settings(&flags, &Config::new(), "cfg")
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("Invalid --upload-concurrency: \"65\"."),
            "{err}"
        );
        let config: Config = serde_json::from_value(json!({"settings": {"chat": 42.5}})).unwrap();
        assert!(resolve_settings(&Overrides::default(), &config, "cfg").is_err());
    }

    #[test]
    fn keys_and_numbers() {
        assert_eq!(canonical_key("chunk-size"), Some("chunkSize"));
        assert_eq!(canonical_key("CHUNKSIZE"), Some("chunkSize"));
        assert_eq!(canonical_key("nope"), None);
        assert_eq!(js_number(""), 0.0);
        assert_eq!(js_number("0x10"), 16.0);
        assert!(js_number("inf").is_nan());
        assert_eq!(
            to_json(&SettingValue::Chat(Some("-100123".into()))),
            json!(-100123)
        );
    }
}
