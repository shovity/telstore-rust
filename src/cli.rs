//! Reading the command line: which command, which arguments, which options. The option
//! parsing follows Node's `util.parseArgs` in strict mode, errors included, because that is
//! what the original build answered with.

use anyhow::{Result, bail};

use crate::text::archive_name;

pub const HELP: &str = include_str!("help.txt");

const SHORTCUTS: [&str; 2] = ["tarc", "tarx"];

const SUBCOMMANDS: [&str; 14] = [
    "login", "logout", "down", "list", "restore", "verify", "delete", "join", "status", "config",
    "token", "help", "tarc", "tarx",
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Options {
    pub chat: Option<String>,
    pub chunk_size: Option<String>,
    pub upload_concurrency: Option<String>,
    pub download_concurrency: Option<String>,
    pub out: Option<String>,
    pub note: Option<String>,
    pub encrypt: bool,
    pub limit: Option<String>,
    pub search: Option<String>,
    pub verbose: bool,
    pub unset: bool,
    pub yes: bool,
    pub token: bool,
    pub help: bool,
}

impl Options {
    pub fn overrides(&self) -> crate::settings::Overrides {
        crate::settings::Overrides {
            chat: self.chat.clone(),
            chunk_size: self.chunk_size.clone(),
            upload_concurrency: self.upload_concurrency.clone(),
            download_concurrency: self.download_concurrency.clone(),
            limit: self.limit.clone(),
            verbose: self.verbose,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Text,
    Flag,
}

fn kind_of(name: &str) -> Option<Kind> {
    match name {
        "chat"
        | "chunk-size"
        | "upload-concurrency"
        | "download-concurrency"
        | "out"
        | "note"
        | "limit"
        | "search" => Some(Kind::Text),
        "encrypt" | "verbose" | "unset" | "yes" | "token" | "help" => Some(Kind::Flag),
        _ => None,
    }
}

fn set_text(options: &mut Options, name: &str, value: String) {
    let slot = match name {
        "chat" => &mut options.chat,
        "chunk-size" => &mut options.chunk_size,
        "upload-concurrency" => &mut options.upload_concurrency,
        "download-concurrency" => &mut options.download_concurrency,
        "out" => &mut options.out,
        "note" => &mut options.note,
        "limit" => &mut options.limit,
        _ => &mut options.search,
    };
    *slot = Some(value);
}

fn set_flag(options: &mut Options, name: &str) {
    match name {
        "encrypt" => options.encrypt = true,
        "verbose" => options.verbose = true,
        "unset" => options.unset = true,
        "yes" => options.yes = true,
        "token" => options.token = true,
        _ => options.help = true,
    }
}

fn unknown(option: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "Unknown option '{option}'. To specify a positional argument starting with a '-', place it at the end of the \
         command after '--', as in '-- \"{option}\""
    )
}

fn option_like(value: &str) -> bool {
    value.len() > 1 && value.starts_with('-')
}

struct ParsedArgs {
    options: Options,
    positionals: Vec<String>,
    /// Index in the argument list of each positional.
    positional_at: Vec<usize>,
    /// Index of the last `--note`.
    note_at: Option<usize>,
}

fn parse_args(args: &[String]) -> Result<ParsedArgs> {
    let mut options = Options::default();
    let mut positionals = Vec::new();
    let mut positional_at = Vec::new();
    let mut note_at = None;
    let mut i = 0;

    while i < args.len() {
        let arg = &args[i];
        let index = i;
        i += 1;

        if arg == "--" {
            for (n, rest) in args[i..].iter().enumerate() {
                positionals.push(rest.clone());
                positional_at.push(i + n);
            }
            break;
        }

        if let Some(long) = arg.strip_prefix("--") {
            let (name, inline) = match long.split_once('=') {
                Some((name, value)) => (name, Some(value.to_string())),
                None => (long, None),
            };
            let Some(kind) = kind_of(name) else {
                return Err(unknown(&format!("--{name}")));
            };
            match kind {
                Kind::Flag => {
                    if inline.is_some() {
                        bail!("Option '--{name}' does not take an argument");
                    }
                    set_flag(&mut options, name);
                }
                Kind::Text => {
                    let value = match inline {
                        Some(value) => value,
                        None => {
                            let Some(next) = args.get(i) else {
                                bail!("Option '--{name} <value>' argument missing");
                            };
                            if option_like(next) {
                                bail!(
                                    "Option '--{name}' argument is ambiguous.\nDid you forget to specify the option \
                                     argument for '--{name}'?\nTo specify an option argument starting with a dash use \
                                     '--{name}=-XYZ'."
                                );
                            }
                            i += 1;
                            next.clone()
                        }
                    };
                    if name == "note" {
                        note_at = Some(index);
                    }
                    set_text(&mut options, name, value);
                }
            }
            continue;
        }

        if arg.len() > 1 && arg.starts_with('-') {
            for c in arg.chars().skip(1) {
                if c != 'h' {
                    return Err(unknown(&format!("-{c}")));
                }
                options.help = true;
            }
            continue;
        }

        positionals.push(arg.clone());
        positional_at.push(index);
    }

    Ok(ParsedArgs {
        options,
        positionals,
        positional_at,
        note_at,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parsed {
    pub command: String,
    pub args: Vec<String>,
    pub options: Options,
    pub files_after_note: bool,
    pub child_argv: Option<Vec<String>>,
    pub shortcut: Option<&'static str>,
}

fn is_negative_integer(text: &str) -> bool {
    text.strip_prefix('-')
        .is_some_and(|d| !d.is_empty() && d.chars().all(|c| c.is_ascii_digit()))
}

/// A channel id is negative, and the parser would read it as an option.
fn protect_negative_chat_ids(argv: &[String]) -> Vec<String> {
    let mut safe = Vec::new();
    let mut i = 0;
    while i < argv.len() {
        if argv[i] == "--" {
            safe.extend_from_slice(&argv[i..]);
            return safe;
        }
        if argv[i] == "--chat" && argv.get(i + 1).is_some_and(|v| is_negative_integer(v)) {
            safe.push(format!("--chat={}", argv[i + 1]));
            i += 2;
            continue;
        }
        if is_negative_integer(&argv[i]) {
            safe.push("--".into());
            safe.extend_from_slice(&argv[i..]);
            return safe;
        }
        safe.push(argv[i].clone());
        i += 1;
    }
    safe
}

fn require_one_backup_id(ids: &[String], what: &str) -> Result<()> {
    if ids.is_empty() {
        bail!("Missing backup id. Example: telstore {what} telstore-20260905-7f3a91");
    }
    if ids.len() > 1 {
        bail!(
            "One command reads one stream, so {what} takes one backup id and got {}: {}. Run telstore once per backup.",
            ids.len(),
            ids.join(", ")
        );
    }
    Ok(())
}

fn parsed(
    command: &str,
    args: Vec<String>,
    options: Options,
    files_after_note: bool,
    child_argv: Option<Vec<String>>,
) -> Parsed {
    Parsed {
        command: command.into(),
        args,
        options,
        files_after_note,
        child_argv,
        shortcut: None,
    }
}

fn route_line(argv: &[String]) -> Result<Parsed> {
    let (head, child_argv) = match argv.iter().position(|a| a == "--") {
        Some(at) => (&argv[..at], Some(argv[at + 1..].to_vec())),
        None => (argv, None),
    };

    let ParsedArgs {
        options: values,
        positionals,
        positional_at,
        note_at,
    } = parse_args(&protect_negative_chat_ids(head))?;

    let files_after_note = note_at.is_some_and(|at| positional_at.iter().any(|&p| p > at));
    let first = positionals.first().cloned();
    let rest: Vec<String> = positionals.iter().skip(1).cloned().collect();

    if values.help || first.as_deref() == Some("help") {
        return Ok(parsed(
            "help",
            Vec::new(),
            values,
            files_after_note,
            child_argv,
        ));
    }

    if child_argv.as_ref().is_some_and(|c| c.is_empty()) {
        bail!(
            "Missing the command after --: telstore has nothing to run and store. Example: telstore a.tar -- tar cf - ./a"
        );
    }

    if child_argv.is_some() {
        if let Some(first) = first.as_deref() {
            if SHORTCUTS.contains(&first) {
                bail!(
                    "{first} already is the command it runs, so it cannot be followed by another one. Drop the -- to \
                     use {first}, or drop {first} to write the command out yourself."
                );
            }
            if SUBCOMMANDS.contains(&first) {
                if first != "restore" {
                    bail!(
                        "{first} takes no command after --. An upload (telstore a.tar -- tar cf - ./a) and a restore \
                         (telstore restore <id> -- tar xf -) are the two that run one."
                    );
                }
                require_one_backup_id(&rest, "restore")?;
                if values.out.is_some() {
                    bail!(
                        "A restore into a command writes no file, so --out has nothing to place: the bytes go to the \
                         command on its stdin. Tell the command where to put them instead (telstore restore <id> -- tar \
                         xf - -C ./here)."
                    );
                }
                return Ok(parsed(first, rest, values, files_after_note, child_argv));
            }
        }

        if positionals.is_empty() {
            bail!(
                "Missing a name before --. telstore stores what the command writes under a name you choose, and there \
                 is nothing to take one from. Example: telstore a.tar -- tar cf - ./a"
            );
        }
        if positionals.len() > 1 {
            bail!(
                "One command produces one stream, so telstore takes one name before -- and got {}: {}. Run telstore \
                 once per backup.",
                positionals.len(),
                positionals.join(", ")
            );
        }
        return Ok(parsed(
            "upload",
            positionals,
            values,
            files_after_note,
            child_argv,
        ));
    }

    let Some(first) = first else {
        if let Some(chat) = values.chat.as_deref().filter(|c| !c.is_empty()) {
            bail!(
                "Nothing to upload. To change the destination for good, run \"telstore config chat {chat}\". To use \
                 it for one run, pass --chat alongside a file or a command."
            );
        }
        return Ok(parsed(
            "help",
            Vec::new(),
            values,
            files_after_note,
            child_argv,
        ));
    };

    if first == "tarc" {
        let Some(name) = rest.first() else {
            bail!(
                "Missing a name for the backup. tarc stores the archive under a name you choose. Example: telstore \
                 tarc a.tar.gz ./a"
            );
        };
        let paths = &rest[1..];
        if paths.is_empty() {
            bail!(
                "Nothing to archive: tarc needs the paths to put in {name}. Example: telstore tarc a.tar.gz ./a"
            );
        }
        let mut child = vec![
            "tar".to_string(),
            if values.verbose { "czvf" } else { "czf" }.into(),
            "-".into(),
        ];
        child.extend_from_slice(paths);
        return Ok(Parsed {
            command: "upload".into(),
            args: vec![archive_name(name)],
            options: values,
            files_after_note,
            child_argv: Some(child),
            shortcut: Some("tarc"),
        });
    }

    if first == "tarx" {
        require_one_backup_id(&rest, "tarx")?;
        let mut child = vec![
            "tar".to_string(),
            if values.verbose { "xzvf" } else { "xzf" }.into(),
            "-".into(),
        ];
        if let Some(out) = &values.out {
            child.push("-C".into());
            child.push(out.clone());
        }
        return Ok(Parsed {
            command: "restore".into(),
            args: rest,
            options: values,
            files_after_note,
            child_argv: Some(child),
            shortcut: Some("tarx"),
        });
    }

    if first == "join" {
        if rest.is_empty() {
            bail!(
                "Missing the manifest to join. Example: telstore join ./telstore-20260905-7f3a91.manifest.json"
            );
        }
        if rest.len() > 1 {
            bail!(
                "join takes one manifest and got {}: {}. Run it once per backup.",
                rest.len(),
                rest.join(", ")
            );
        }
    }

    if SUBCOMMANDS.contains(&first.as_str()) {
        return Ok(parsed(&first, rest, values, files_after_note, child_argv));
    }

    Ok(parsed(
        "upload",
        positionals,
        values,
        files_after_note,
        child_argv,
    ))
}

/// Encryption is decided when a backup is made; every command that reads one learns it from
/// the manifest.
pub fn route(argv: &[String]) -> Result<Parsed> {
    let parsed = route_line(argv)?;

    if parsed.options.encrypt && parsed.command != "upload" && parsed.command != "help" {
        bail!(
            "--encrypt applies to uploads only. restore, tarx and join see from the manifest that a backup is \
             encrypted and ask for its password by themselves."
        );
    }

    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(line: &str) -> Result<Parsed> {
        let argv: Vec<String> = line.split_whitespace().map(String::from).collect();
        route(&argv)
    }

    #[test]
    fn routes_the_common_lines() {
        let p = r("a.tar b.tar --chat me").unwrap();
        assert_eq!(p.command, "upload");
        assert_eq!(p.args, vec!["a.tar", "b.tar"]);
        assert_eq!(p.options.chat.as_deref(), Some("me"));

        assert_eq!(r("").unwrap().command, "help");
        assert_eq!(r("-h list").unwrap().command, "help");

        let p = r("config chat -100123").unwrap();
        assert_eq!(
            (p.command.as_str(), p.args.clone()),
            ("config", vec!["chat".to_string(), "-100123".to_string()])
        );

        let p = r("list --chat -100123").unwrap();
        assert_eq!(p.options.chat.as_deref(), Some("-100123"));

        let p = r("tarc a ./x ./y --verbose").unwrap();
        assert_eq!(p.args, vec!["a.tar.gz"]);
        assert_eq!(
            p.child_argv.unwrap(),
            vec!["tar", "czvf", "-", "./x", "./y"]
        );

        let p = r("tarx id --out d").unwrap();
        assert_eq!(p.child_argv.unwrap(), vec!["tar", "xzf", "-", "-C", "d"]);

        let p = r("a.tar -- tar cf - ./a").unwrap();
        assert_eq!(p.child_argv.unwrap(), vec!["tar", "cf", "-", "./a"]);

        assert!(r("--note x a b").unwrap().files_after_note);
        assert!(!r("a b --note x").unwrap().files_after_note);
    }

    #[test]
    fn refuses_like_parse_args() {
        assert_eq!(
            r("--chat").unwrap_err().to_string(),
            "Option '--chat <value>' argument missing"
        );
        assert_eq!(
            r("--yes=1").unwrap_err().to_string(),
            "Option '--yes' does not take an argument"
        );
        assert!(
            r("--chat --verbose")
                .unwrap_err()
                .to_string()
                .starts_with("Option '--chat' argument is ambiguous.\n")
        );
        assert_eq!(
            r("-x").unwrap_err().to_string(),
            "Unknown option '-x'. To specify a positional argument starting with a '-', place it at the end of the \
             command after '--', as in '-- \"-x\""
        );
        assert!(
            r("list --encrypt")
                .unwrap_err()
                .to_string()
                .starts_with("--encrypt applies")
        );
        assert!(
            r("--chat me")
                .unwrap_err()
                .to_string()
                .starts_with("Nothing to upload.")
        );
        assert!(
            r("list -- x")
                .unwrap_err()
                .to_string()
                .starts_with("list takes no command")
        );
        assert!(
            r("a b -- x")
                .unwrap_err()
                .to_string()
                .starts_with("One command produces one stream")
        );
        assert!(
            r("restore a --out x -- tar")
                .unwrap_err()
                .to_string()
                .starts_with("A restore into a command")
        );
    }
}
