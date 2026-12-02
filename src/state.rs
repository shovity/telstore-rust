//! What telstore keeps on this machine besides the config: resume records for uploads and
//! restores under `~/.telstore/state`, and the temporary chunk files under `~/.telstore/tmp`.
//!
//! Records are untrusted input — a truncated write or a hand edit can mangle one — so readers
//! skip a record they cannot read rather than letting it hide the others.

use std::path::{Component, Path, PathBuf};

use anyhow::Result;
use serde_json::{Map, Value};
use sha1::{Digest, Sha1};

use crate::config::write_json_atomic;
use crate::js::number_string;

pub type Record = Map<String, Value>;

pub fn state_dir(config_dir: &Path) -> PathBuf {
    config_dir.join("state")
}

/// Under `~/.telstore` rather than the system temp directory: `/tmp` is tmpfs on many Linux
/// distributions, and "borrow one chunk of disk" would silently mean "borrow 1800MB of RAM".
pub fn temp_dir_for(config_dir: &Path) -> PathBuf {
    config_dir.join("tmp")
}

/// `path.resolve(cwd, p)`: absolute, with `.` and `..` folded lexically.
pub fn resolve_path(cwd: &Path, p: &Path) -> PathBuf {
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    };
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub fn resolve(p: impl AsRef<Path>) -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_default();
    resolve_path(&cwd, p.as_ref())
}

#[derive(Debug, Clone)]
pub struct TempChunk {
    pub name: String,
    pub file: PathBuf,
    pub size: Option<u64>,
}

/// What is in the temp directory now. Named, never removed: from outside the run that owns
/// one, a file being filled right now and a file left by a run that died are the same file.
pub fn list_temp_chunks(config_dir: &Path) -> Result<Vec<TempChunk>> {
    let dir = temp_dir_for(config_dir);
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };

    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();

    let mut found = Vec::new();
    for name in names {
        let file = dir.join(&name);
        let mut size = None;
        if let Ok(meta) = std::fs::metadata(&file) {
            if !meta.is_file() {
                continue;
            }
            size = Some(meta.len());
        }
        found.push(TempChunk { name, file, size });
    }
    Ok(found)
}

fn sha1_hex(text: &str) -> String {
    hex::encode(Sha1::digest(text.as_bytes()))
}

/// The record key of a file upload: the path, size and mtime it started from.
pub fn state_key(abs_path: &str, size: u64, mtime_ms: f64) -> String {
    sha1_hex(&format!("{abs_path}:{size}:{}", number_string(mtime_ms)))
}

/// Where an encrypted upload's record is filed, so an older build that never reads `enc`
/// misses it instead of finishing the backup in plain.
pub fn encrypted_state_key(abs_path: &str, size: u64, mtime_ms: f64) -> String {
    sha1_hex(&format!(
        "enc:{abs_path}:{size}:{}",
        number_string(mtime_ms)
    ))
}

pub fn state_file(key: &str, config_dir: &Path) -> PathBuf {
    state_dir(config_dir).join(format!("{key}.json"))
}

/// A stream has no path, size or mtime; the backup id is what holds still.
pub fn stream_key(backup_id: &str) -> String {
    sha1_hex(&format!("stream:{backup_id}"))
}

const RESTORE_PREFIX: &str = "restore-";

pub fn restore_key(backup_id: &str, abs_target: &str) -> String {
    sha1_hex(&format!("{backup_id}:{abs_target}"))
}

pub fn restore_file(key: &str, config_dir: &Path) -> PathBuf {
    state_dir(config_dir).join(format!("{RESTORE_PREFIX}{key}.json"))
}

fn record_names(config_dir: &Path, restores: bool) -> Result<Vec<String>> {
    let entries = match std::fs::read_dir(state_dir(config_dir)) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".json") && name.starts_with(RESTORE_PREFIX) == restores)
        .collect();
    names.sort();
    Ok(names)
}

fn key_of_name(name: &str) -> String {
    let base = &name[..name.len() - ".json".len()];
    base.strip_prefix(RESTORE_PREFIX)
        .unwrap_or(base)
        .to_string()
}

/// A record that is missing or not JSON reads as absent: one corrupt file must not hide the
/// other records still waiting to be finished.
fn read_record(file: &Path) -> Result<Option<Value>> {
    match std::fs::read(file) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes).ok()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn as_record(value: Option<Value>) -> Option<Record> {
    match value {
        Some(Value::Object(map)) => Some(map),
        _ => None,
    }
}

fn remove_record(file: &Path) -> Result<()> {
    match std::fs::remove_file(file) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// When a record last made progress. A failed stat yields an unknown time that sorts last.
fn record_mtime(file: &Path) -> f64 {
    std::fs::metadata(file)
        .map(|m| crate::js::mtime_ms(&m))
        .unwrap_or(0.0)
}

pub fn load_state(key: &str, config_dir: &Path) -> Result<Option<Value>> {
    read_record(&state_file(key, config_dir))
}

pub fn save_state(key: &str, state: &Record, config_dir: &Path) -> Result<()> {
    write_json_atomic(&state_file(key, config_dir), &Value::Object(state.clone()))
}

pub fn mark_chunk_done(
    key: &str,
    state: &mut Record,
    i: u64,
    entry: Record,
    config_dir: &Path,
) -> Result<()> {
    let mut updated = state.clone();
    let mut done = match updated.get("done") {
        Some(Value::Object(map)) => map.clone(),
        _ => Map::new(),
    };
    done.insert(i.to_string(), Value::Object(entry));
    updated.insert("done".into(), Value::Object(done));
    save_state(key, &updated, config_dir)?;
    *state = updated;
    Ok(())
}

pub fn clear_state(key: &str, config_dir: &Path) -> Result<()> {
    remove_record(&state_file(key, config_dir))
}

pub fn load_restore(key: &str, config_dir: &Path) -> Result<Option<Value>> {
    read_record(&restore_file(key, config_dir))
}

pub fn save_restore(key: &str, record: &Value, config_dir: &Path) -> Result<()> {
    write_json_atomic(&restore_file(key, config_dir), record)
}

pub fn clear_restore(key: &str, config_dir: &Path) -> Result<()> {
    remove_record(&restore_file(key, config_dir))
}

pub const MAX_STATES: usize = 20;

/// Keeps the newest upload records and returns the ones dropped, so the caller can name them:
/// after this the id is the only way left to find those chunks in the chat.
pub fn prune_states(config_dir: &Path, keep: usize) -> Result<Vec<Record>> {
    let mut files = Vec::new();
    for name in record_names(config_dir, false)? {
        let file = state_dir(config_dir).join(&name);
        match std::fs::metadata(&file) {
            Ok(meta) => files.push((key_of_name(&name), file, crate::js::mtime_ms(&meta))),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }

    files.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal));

    let mut dropped = Vec::new();
    for (key, file, _) in files.into_iter().skip(keep) {
        let state = as_record(load_state(&key, config_dir)?);
        std::fs::remove_file(&file)?;
        if let Some(state) = state
            && state
                .get("id")
                .is_some_and(|id| !matches!(id, Value::Null | Value::Bool(false)) && id != "")
        {
            dropped.push(state);
        }
    }
    Ok(dropped)
}

#[derive(Debug, Clone)]
pub struct Listed {
    pub key: String,
    pub record: Record,
    pub mtime_ms: f64,
}

pub fn list_states(config_dir: &Path) -> Result<Vec<Listed>> {
    let mut states = Vec::new();
    for name in record_names(config_dir, false)? {
        let key = key_of_name(&name);
        let Some(record) = as_record(load_state(&key, config_dir)?) else {
            continue;
        };
        states.push(Listed {
            key,
            record,
            mtime_ms: record_mtime(&state_dir(config_dir).join(&name)),
        });
    }
    Ok(states)
}

#[derive(Debug, Clone)]
pub struct Found {
    pub key: String,
    pub file: PathBuf,
    pub record: Record,
}

/// Every upload record claiming this id, matched on the id inside each file.
pub fn find_states(backup_id: &str, config_dir: &Path) -> Result<Vec<Found>> {
    let mut found = Vec::new();
    for name in record_names(config_dir, false)? {
        let key = key_of_name(&name);
        let Some(record) = as_record(load_state(&key, config_dir)?) else {
            continue;
        };
        if record.get("id").and_then(|v| v.as_str()) == Some(backup_id) {
            found.push(Found {
                file: state_file(&key, config_dir),
                key,
                record,
            });
        }
    }
    Ok(found)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resume {
    Ok,
    Stream,
    Missing,
    Unreadable,
    NotAFile,
    Damaged,
    Changed,
}

/// Whether a record can still be resumed: exactly when the file on disk still hashes to the
/// key this record is filed under. Never fails.
pub fn can_resume(key: &str, state: &Record) -> Resume {
    if state.get("kind").and_then(|v| v.as_str()) == Some("stream") {
        return Resume::Stream;
    }

    let Some(path) = state.get("path").and_then(|v| v.as_str()) else {
        return Resume::Unreadable;
    };

    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Resume::Missing,
        Err(_) => return Resume::Unreadable,
    };

    if !meta.is_file() {
        return Resume::NotAFile;
    }

    let encrypted = state
        .get("enc")
        .is_some_and(|v| !matches!(v, Value::Null | Value::Bool(false)));
    let mtime = crate::js::mtime_ms(&meta);
    let plain = state_key(path, meta.len(), mtime);
    let sealed = encrypted_state_key(path, meta.len(), mtime);
    let (own, other) = if encrypted {
        (sealed, plain)
    } else {
        (plain, sealed)
    };

    if key == other {
        return Resume::Damaged;
    }
    if key != own {
        return Resume::Changed;
    }
    Resume::Ok
}

pub const MAX_RESTORES: usize = 20;

/// Restore records worth printing: a record with no id or no target names nothing.
pub fn list_restores(config_dir: &Path) -> Result<Vec<Listed>> {
    let mut restores = Vec::new();
    for name in record_names(config_dir, true)? {
        let key = key_of_name(&name);
        let Some(record) = as_record(load_restore(&key, config_dir)?) else {
            continue;
        };
        if !record.get("id").is_some_and(Value::is_string)
            || !record.get("target").is_some_and(Value::is_string)
        {
            continue;
        }
        restores.push(Listed {
            key,
            record,
            mtime_ms: record_mtime(&state_dir(config_dir).join(&name)),
        });
    }
    Ok(restores)
}

/// Removes the signposts, never the .partial they point at.
pub fn prune_restores(config_dir: &Path, keep: usize) -> Result<()> {
    let mut files = Vec::new();
    for name in record_names(config_dir, true)? {
        let file = state_dir(config_dir).join(&name);
        match std::fs::metadata(&file) {
            Ok(meta) => files.push((file, crate::js::mtime_ms(&meta))),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    files.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    for (file, _) in files.into_iter().skip(keep) {
        remove_record(&file)?;
    }
    Ok(())
}

pub fn find_restores(backup_id: &str, config_dir: &Path) -> Result<Vec<Found>> {
    let mut found = Vec::new();
    for name in record_names(config_dir, true)? {
        let key = key_of_name(&name);
        let Some(record) = as_record(load_restore(&key, config_dir)?) else {
            continue;
        };
        if record.get("id").and_then(|v| v.as_str()) == Some(backup_id) {
            found.push(Found {
                file: restore_file(&key, config_dir),
                key,
                record,
            });
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_match_the_javascript_build() {
        // sha1("/a/b.tar:10:1733128000123.4563"), as node computes it.
        assert_eq!(
            state_key("/a/b.tar", 10, 1733128000123.4563),
            sha1_hex("/a/b.tar:10:1733128000123.4563")
        );
        assert_eq!(stream_key("x"), sha1_hex("stream:x"));
        assert_eq!(state_key("/a", 1, 5.0), sha1_hex("/a:1:5"));
    }

    #[test]
    fn resolves_paths_lexically() {
        assert_eq!(
            resolve_path(Path::new("/a/b"), Path::new("../c/./d")),
            PathBuf::from("/a/c/d")
        );
        assert_eq!(
            resolve_path(Path::new("/a"), Path::new("/x/../y")),
            PathBuf::from("/y")
        );
    }

    #[test]
    fn prunes_the_oldest_and_names_them() {
        let dir = std::env::temp_dir().join(format!("telstore-state-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for n in 0..3 {
            let mut r = Record::new();
            r.insert("id".into(), Value::from(format!("id{n}")));
            r.insert("chat".into(), Value::from("me"));
            save_state(&format!("{n:040}"), &r, &dir).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let dropped = prune_states(&dir, 2).unwrap();
        assert_eq!(dropped.len(), 1);
        assert_eq!(dropped[0]["id"], "id0");
        assert_eq!(list_states(&dir).unwrap().len(), 2);
        assert_eq!(find_states("id2", &dir).unwrap().len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
