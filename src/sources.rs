//! What a command line names and what telstore uploads are not the same list: a folder stands
//! for the files one level inside it, and a pattern for the names that match.

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    pub path: String,
    pub reason: String,
}

fn is_hidden(name: &str) -> bool {
    name.starts_with('.')
}

fn is_pattern(text: &str) -> bool {
    text.contains('*') || text.contains('?')
}

/// `*` and `?` mean what they mean in a shell; everything else is a literal.
pub fn glob_match(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    let (mut pi, mut ni) = (0, 0);
    let (mut star, mut mark) = (None, 0);
    while ni < n.len() {
        if pi < p.len() && (p[pi] == '?' && n[ni] != '/' || p[pi] == n[ni] && p[pi] != '*') {
            pi += 1;
            ni += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ni;
            pi += 1;
        } else if let Some(s) = star {
            if n[mark] == '/' {
                return false;
            }
            pi = s + 1;
            mark += 1;
            ni = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

enum Kind {
    File,
    Skip(String),
}

fn classify(full: &Path) -> Kind {
    match std::fs::metadata(full) {
        Ok(meta) if meta.is_file() => Kind::File,
        Ok(meta) if meta.is_dir() => Kind::Skip("directory".into()),
        Ok(_) => Kind::Skip("not a file".into()),
        Err(err) => Kind::Skip(format!("cannot be read ({})", io_code(&err))),
    }
}

/// The short error code Node would print (`EACCES`, `ELOOP`, ...).
pub fn io_code(err: &std::io::Error) -> String {
    use std::io::ErrorKind::*;
    match err.kind() {
        NotFound => "ENOENT".into(),
        PermissionDenied => "EACCES".into(),
        _ => match err.raw_os_error() {
            Some(40) => "ELOOP".into(),
            Some(20) => "ENOTDIR".into(),
            _ => err.to_string(),
        },
    }
}

fn read_entries(dir: &Path) -> std::io::Result<Vec<String>> {
    let mut names: Vec<String> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    Ok(names)
}

/// Node's `path.join`, which also drops a leading `./`.
fn join(dir: &str, name: &str) -> String {
    let joined = Path::new(dir).join(name);
    let text = joined.to_string_lossy().into_owned();
    text.strip_prefix("./").map(str::to_string).unwrap_or(text)
}

fn expand_directory(dir: &str, skipped: &mut Vec<Skipped>) -> Result<Vec<String>> {
    let mut paths = Vec::new();
    let mut folders = Vec::new();

    for name in read_entries(Path::new(dir))? {
        if is_hidden(&name) {
            continue;
        }
        let full = join(dir, &name);
        match classify(Path::new(&full)) {
            Kind::File => paths.push(full),
            Kind::Skip(reason) => {
                if reason == "directory" {
                    folders.push(name);
                }
                skipped.push(Skipped { path: full, reason });
            }
        }
    }

    if paths.is_empty() {
        let mut message = format!(
            "{dir} has no files to upload — telstore reads one level down and leaves hidden files alone."
        );
        if !folders.is_empty() {
            message.push_str(&format!(
                " telstore does not walk into the folders inside it ({}) — name one of those instead.",
                folders.join(", ")
            ));
        }
        bail!(message);
    }

    Ok(paths)
}

fn dirname(path: &str) -> String {
    match Path::new(path).parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_string_lossy().into_owned(),
        _ => {
            if path.starts_with('/') {
                "/".into()
            } else {
                ".".into()
            }
        }
    }
}

fn expand_pattern(pattern: &str) -> Result<Vec<String>> {
    let dir = dirname(pattern);
    let base = crate::manifest::js_basename(pattern);

    if is_pattern(&dir) {
        bail!(
            "Wildcards only work in the last part of a path, and {pattern} has one earlier: telstore does not \
             walk folders looking for matches."
        );
    }

    let entries = match read_entries(Path::new(&dir)) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            bail!("No file matches {pattern}: {dir} does not exist.")
        }
        Err(err) => return Err(err.into()),
    };

    let mut paths = Vec::new();
    for name in entries {
        // A pattern that does not start with a dot does not go looking for hidden files.
        if is_hidden(&name) && !is_hidden(&base) {
            continue;
        }
        if !glob_match(&base, &name) {
            continue;
        }
        let full = join(&dir, &name);
        if matches!(classify(Path::new(&full)), Kind::File) {
            paths.push(full);
        }
    }

    if paths.is_empty() {
        bail!(
            "No file matches {pattern} in {dir}. Note that the shell usually expands patterns itself, so a \
             quoted one reaches telstore exactly as typed."
        );
    }

    Ok(paths)
}

/// Turns the positionals of an upload into the files it will actually send. A name that is
/// neither a folder nor a pattern is handed on untouched, missing ones included.
pub fn expand_sources(args: &[String]) -> Result<(Vec<String>, Vec<Skipped>)> {
    let mut paths = Vec::new();
    let mut skipped = Vec::new();

    for arg in args {
        if is_pattern(arg) {
            paths.extend(expand_pattern(arg)?);
            continue;
        }

        match std::fs::metadata(arg) {
            Ok(meta) if meta.is_dir() => paths.extend(expand_directory(arg, &mut skipped)?),
            _ => paths.push(arg.clone()),
        }
    }

    Ok((paths, skipped))
}

pub fn path_buf(text: &str) -> PathBuf {
    PathBuf::from(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs() {
        assert!(glob_match("*.tar", "a.tar"));
        assert!(!glob_match("*.tar", "a.tar.gz"));
        assert!(glob_match("a?c*", "abc.d"));
        assert!(glob_match("[x].tar", "[x].tar"));
        assert!(!glob_match("a*", "b"));
    }

    #[test]
    fn expands_folders_and_patterns() {
        let root = std::env::temp_dir().join(format!("telstore-src-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sub")).unwrap();
        for name in ["b.tar", "a.tar", ".hidden", "c.txt"] {
            std::fs::write(root.join(name), b"x").unwrap();
        }
        let dir = root.to_string_lossy().into_owned();
        let (paths, skipped) = expand_sources(std::slice::from_ref(&dir)).unwrap();
        assert_eq!(
            paths,
            vec![
                format!("{dir}/a.tar"),
                format!("{dir}/b.tar"),
                format!("{dir}/c.txt")
            ]
        );
        assert_eq!(
            skipped,
            vec![Skipped {
                path: format!("{dir}/sub"),
                reason: "directory".into()
            }]
        );

        let (paths, _) = expand_sources(&[format!("{dir}/*.tar")]).unwrap();
        assert_eq!(paths.len(), 2);
        assert!(
            expand_sources(&[format!("{dir}/*.zip")])
                .unwrap_err()
                .to_string()
                .starts_with("No file matches")
        );
        assert!(
            expand_sources(&[format!("{dir}/*/x")])
                .unwrap_err()
                .to_string()
                .starts_with("Wildcards")
        );
        std::fs::remove_dir_all(&root).unwrap();
    }
}
