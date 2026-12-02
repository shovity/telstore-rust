//! Pure string rules: tar names, shell quoting, how a destination is spoken about.

// ---------------------------------------------------------------------------------------------
// tar
// ---------------------------------------------------------------------------------------------

/// What the tar shortcuts know about names. `tarc` always compresses, so the stored name has to
/// say so: a backup called a.tar holding gzip bytes would be a name that lies to whoever
/// restores it.
const GZIP_SUFFIXES: [&str; 2] = [".tar.gz", ".tgz"];

pub fn is_gzip_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    GZIP_SUFFIXES.iter().any(|suffix| lower.ends_with(suffix))
}

/// Appended in lower case, matched without case: A.TAR becomes A.TAR.gz rather than
/// A.TAR.tar.gz, because the capitals are how someone typed it and not a second intention.
pub fn archive_name(name: &str) -> String {
    if is_gzip_name(name) {
        return name.to_string();
    }
    if name.to_lowercase().ends_with(".tar") {
        return format!("{name}.gz");
    }
    format!("{name}.tar.gz")
}

// ---------------------------------------------------------------------------------------------
// shell
// ---------------------------------------------------------------------------------------------

fn is_bare(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_@%+:,./-".contains(c))
}

/// A command meant to be pasted has to survive the shell that receives it.
pub fn shell_arg(text: &str) -> String {
    if is_bare(text) {
        text.to_string()
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

/// The one line in telstore that destroys data when it is wrong. `delete` resolves its own
/// destination from config and fires the recorded message ids at whatever peer that is, so the
/// chat is always named when it is known. The chatless form is for the one caller that does
/// not know where the chunks went.
pub fn delete_command(id: &str, chat: Option<&str>) -> String {
    let where_ = chat
        .map(|c| crate::js::js_trim(c).to_string())
        .unwrap_or_default();
    if where_.is_empty() {
        format!("telstore delete {}", shell_arg(id))
    } else {
        format!(
            "telstore delete {} --chat {}",
            shell_arg(id),
            shell_arg(&where_)
        )
    }
}

// ---------------------------------------------------------------------------------------------
// chat
// ---------------------------------------------------------------------------------------------

/// Whether a destination is written as a chat id (`-100123`, `42`).
pub fn is_numeric_target(text: &str) -> bool {
    let digits = text.strip_prefix('-').unwrap_or(text);
    !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit())
}

/// The destination a person typed, trimmed. A numeric id is kept as its digits: JavaScript
/// stored it as a number, and `String(number)` of an id is the same digits back — except for
/// leading zeros and a `-0`, which the number form drops.
pub fn normalize_chat_target(input: &str) -> anyhow::Result<String> {
    let text = crate::js::js_trim(input);

    if text.is_empty() {
        anyhow::bail!("Destination must not be empty.");
    }

    if is_numeric_target(text) {
        let negative = text.starts_with('-');
        let digits = text.trim_start_matches('-').trim_start_matches('0');
        let digits = if digits.is_empty() { "0" } else { digits };
        let number: f64 = format!("{}{}", if negative { "-" } else { "" }, digits)
            .parse()
            .unwrap_or(0.0);
        return Ok(crate::js::number_string(number));
    }

    Ok(text.to_string())
}

/// Telegram's web client addresses a chat by putting the raw target in the fragment. Saved
/// Messages is reached by the account's own id, which telstore does not know, so it gets no
/// link rather than a guessed one.
pub fn chat_url(chat: &str) -> Option<String> {
    if chat == "me" {
        return None;
    }
    Some(format!("https://web.telegram.org/k/#{chat}"))
}

/// How a destination is spoken about in prose.
pub fn chat_name(chat: &str) -> String {
    if chat == "me" {
        "Saved Messages".into()
    } else {
        chat.to_string()
    }
}

/// A destination is worth more as something clickable than as a raw id.
pub fn describe_chat(chat: &str) -> String {
    chat_url(chat).unwrap_or_else(|| format!("{chat} ({})", chat_name(chat)))
}

// ---------------------------------------------------------------------------------------------
// interrupt wording
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Finished {
    pub path: String,
    pub id: String,
}

#[derive(Debug, Clone, Default)]
pub struct InterruptContext<'a> {
    pub backup_id: Option<&'a str>,
    pub done: &'a [Finished],
    pub stream: bool,
    pub again: bool,
    pub chat: Option<&'a str>,
}

fn basename(path: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string())
}

fn finished_list(done: &[Finished]) -> String {
    let width = done
        .iter()
        .map(|f| crate::js::len16(&basename(&f.path)))
        .max()
        .unwrap_or(0);
    done.iter()
        .map(|f| {
            format!(
                "  {}  {}",
                crate::js::pad_end(&basename(&f.path), width),
                f.id
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// What Ctrl-C means depends on the command that was running: upload has written every
/// finished chunk to a state file, restore keeps its .partial, a stream upload has to unwind.
pub fn interrupt_message(command: Option<&str>, ctx: &InterruptContext) -> String {
    let command = command.unwrap_or("");

    if command == "upload" && ctx.stream {
        let Some(backup_id) = ctx.backup_id else {
            return "\nStopped before anything was sent.\n".into();
        };

        if ctx.again {
            let removal = delete_command(backup_id, ctx.chat);
            return format!(
                "\nLeaving now. Backup {backup_id} may still have chunks in the chat with no manifest \
                 pointing at them — run \"{removal}\" to remove them.\n"
            );
        }

        return format!(
            "\nStopping. Backup {backup_id} was made from a command and cannot be resumed, so \
             telstore is removing the chunks it already sent. This takes a moment — press Ctrl-C \
             again to leave now and clean up by hand.\n"
        );
    }

    if command == "restore" && ctx.stream {
        return "\nStopped. Nothing in the chat changed and nothing was kept on this machine, but the \
                command had already been given part of the backup, so whatever it wrote from that is \
                incomplete. A restore into a command cannot be resumed — run it again from the start.\n"
            .into();
    }

    if command == "upload" {
        let backup = match ctx.backup_id {
            Some(id) => format!("Backup {id} is saved"),
            None => "Progress is saved".into(),
        };

        if !ctx.done.is_empty() {
            return format!(
                "\n{backup}. These are finished and need no second run:\n{}\n\
                 Run telstore again with only the files that are left — repeating the whole command \
                 would upload the finished ones again as new backups. \"telstore status\" shows \
                 what is unfinished.\n",
                finished_list(ctx.done)
            );
        }

        return format!(
            "\n{backup} — run the same command again to continue, or \"telstore status\" to see what is left.\n"
        );
    }

    if command == "restore" {
        if !ctx.done.is_empty() {
            return format!(
                "\nStopped. These are finished and need no second run:\n{}\n\
                 Run telstore again with only the ids that are left — their .partial files are kept, \
                 so those carry on where they stopped. \"telstore status\" shows what is unfinished.\n",
                finished_list(ctx.done)
            );
        }

        let Some(backup_id) = ctx.backup_id else {
            return "\nStopped before anything was written. Run the same command again to start.\n"
                .into();
        };

        return format!(
            "\nBackup {backup_id} kept its .partial file — run the same command again from this \
             directory to carry on, or \"telstore status\" to see what is left.\n"
        );
    }

    if command == "delete" {
        return "\nStopped. Some chunk messages are already gone — run the same command again to \
                finish removing the backup.\n"
            .into();
    }

    if command == "join" {
        return "\nStopped. Nothing was joined — run the same command again to start over.\n"
            .into();
    }

    "\nStopped.\n".into()
}

/// The regex-free C0/C1 check the caption rules use.
pub fn is_control(c: char) -> bool {
    let n = c as u32;
    n <= 0x1f || (0x7f..=0x9f).contains(&n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_names() {
        assert_eq!(archive_name("a.tar"), "a.tar.gz");
        assert_eq!(archive_name("A.TAR"), "A.TAR.gz");
        assert_eq!(archive_name("a.tgz"), "a.tgz");
        assert_eq!(archive_name("dir"), "dir.tar.gz");
        assert!(is_gzip_name("X.TAR.GZ"));
    }

    #[test]
    fn shell_quoting() {
        assert_eq!(shell_arg("/a/b.tar"), "/a/b.tar");
        assert_eq!(shell_arg("a b"), "'a b'");
        assert_eq!(shell_arg("it's"), "'it'\\''s'");
        assert_eq!(shell_arg(""), "''");
        assert_eq!(
            delete_command("id", Some("@x")),
            "telstore delete id --chat @x"
        );
        assert_eq!(delete_command("id", None), "telstore delete id");
    }

    #[test]
    fn chat_targets() {
        assert_eq!(normalize_chat_target(" -100123 ").unwrap(), "-100123");
        assert_eq!(normalize_chat_target("007").unwrap(), "7");
        assert_eq!(normalize_chat_target("@x").unwrap(), "@x");
        assert!(normalize_chat_target("  ").is_err());
        assert_eq!(describe_chat("me"), "me (Saved Messages)");
        assert_eq!(describe_chat("@b"), "https://web.telegram.org/k/#@b");
    }
}
