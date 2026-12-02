//! What the chat shows: chunk captions, the manifest's summary card, and reading that card
//! back. Captions are plain text on purpose — no parse mode, nothing to escape.

use anyhow::{Result, bail};

use crate::js::{is_js_space, len16, one_line};
use crate::progress::format_bytes;
use crate::text::is_control;

/// The hashtag `list --search` narrows with. It rides on the manifest alone, so a twelve-chunk
/// backup is one hit, not thirteen.
pub const MANIFEST_TAG: &str = "#telstore";

pub fn has_control_character(text: &str) -> bool {
    text.chars().any(is_control)
}

/// A hint is printed before anything can prove it genuine, so wherever it reaches a terminal
/// it goes through here first: whitespace folded, every other control character dropped.
pub fn terminal_safe(text: &str) -> String {
    let spaced: String = text
        .chars()
        .map(|c| if is_js_space(c) { ' ' } else { c })
        .collect();
    let clean: String = spaced.chars().filter(|c| !is_control(*c)).collect();
    one_line(&clean)
}

/// Telegram takes 1024 characters in a caption, and the card around the note already spends
/// some of them.
pub const MAX_NOTE_LENGTH: usize = 500;

pub fn parse_note(raw: Option<&str>) -> Result<Option<String>> {
    let Some(raw) = raw else { return Ok(None) };

    let note = one_line(raw);

    if note.is_empty() {
        bail!(
            "--note is empty. Write the note itself, or leave the flag off — a backup with a blank \
             note is one telstore had something to say about and did not."
        );
    }

    let length = len16(&note);
    if length > MAX_NOTE_LENGTH {
        bail!(
            "--note is {length} characters, and a caption has only room for {MAX_NOTE_LENGTH} \
             once the rest of the card has had its share. Shorten it: telstore will not cut it \
             short by itself, because half a note read as a whole one is exactly the kind of \
             plausible wrong answer this tool exists to refuse."
        );
    }

    Ok(Some(note))
}

/// What the card has left once every other line has had its share.
pub const MAX_HINT_LENGTH: usize = 100;

const LOCK_LINE: &str = "🔒 encrypted";

/// Written at the password prompt and shown in the open, so a hint holding the password is a
/// password in the chat.
pub fn parse_hint(raw: Option<&str>, password: Option<&str>) -> Result<Option<String>> {
    let Some(raw) = raw else { return Ok(None) };

    let hint = terminal_safe(raw);

    if hint.is_empty() {
        return Ok(None);
    }

    let length = len16(&hint);
    if length > MAX_HINT_LENGTH {
        bail!(
            "The hint is {length} characters, and the card in the chat has room for \
             {MAX_HINT_LENGTH}. Shorten it: telstore will not cut it short by itself."
        );
    }

    if let Some(password) = password
        && !password.is_empty()
        && hint.to_lowercase().contains(&password.to_lowercase())
    {
        bail!(
            "The hint contains the password itself, and the hint is shown in the chat as plain \
             text. Write something only you would connect with it."
        );
    }

    Ok(Some(hint))
}

fn utc_minutes(created_at: &str) -> String {
    let head: String = created_at.chars().take(16).collect();
    format!("{} UTC", head.replacen('T', " ", 1))
}

/// A stream knows its chunk number and not its count, so its caption carries the number alone.
pub fn chunk_caption(id: &str, number: u64, total: Option<u64>) -> String {
    match total {
        None => format!("📦 {id} · {number}"),
        Some(total) => format!("📦 {id} · {number}/{total}"),
    }
}

pub struct Card<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub size: u64,
    pub chunks: u64,
    pub created_at: &'a str,
    pub note: Option<&'a str>,
    pub encrypted: bool,
    pub hint: Option<&'a str>,
}

pub fn manifest_caption(card: &Card) -> String {
    let mut lines = vec![
        format!("📄 {}", one_line(card.name)),
        format!(
            "💾 {} · {} chunk{}",
            format_bytes(card.size as f64),
            card.chunks,
            if card.chunks == 1 { "" } else { "s" }
        ),
        format!("🆔 {}", card.id),
        format!("📅 {}", utc_minutes(card.created_at)),
    ];
    if let Some(note) = card.note.filter(|n| !n.is_empty()) {
        lines.push(format!("📝 {}", one_line(note)));
    }
    if card.encrypted {
        lines.push(LOCK_LINE.into());
        if let Some(hint) = card.hint.filter(|h| !h.is_empty()) {
            lines.push(format!("💡 {}", one_line(hint)));
        }
    }
    lines.push(String::new());
    lines.push(format!("↩ telstore restore {}", card.id));
    lines.push(MANIFEST_TAG.into());
    lines.join("\n")
}

fn marker(lines: &[&str], emoji: &str) -> Option<String> {
    let prefix = format!("{emoji} ");
    lines
        .iter()
        .find(|line| line.starts_with(&prefix))
        .map(|line| crate::js::js_trim(&line[prefix.len()..]).to_string())
        .filter(|s| !s.is_empty())
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedCard {
    pub id: String,
    pub name: String,
    pub size: String,
    pub chunks: u64,
    pub created_at: String,
    pub note: Option<String>,
    pub encrypted: bool,
    pub hint: Option<String>,
}

/// A caption is text a person can edit. Anything that does not carry the whole card is
/// reported as unknown rather than half-guessed.
pub fn parse_manifest_caption(text: &str) -> Option<ParsedCard> {
    let lines: Vec<&str> = text.split('\n').collect();

    let name = marker(&lines, "📄");
    let totals = marker(&lines, "💾");
    let id = marker(&lines, "🆔");
    let created_at = marker(&lines, "📅");
    let note = marker(&lines, "📝");
    let encrypted = lines.contains(&LOCK_LINE);
    let hint = marker(&lines, "💡");

    let (name, totals, id, created_at) = (name?, totals?, id?, created_at?);

    // `^(.+) · (\d+) chunks?$`
    let rest = totals
        .strip_suffix("chunks")
        .or_else(|| totals.strip_suffix("chunk"))?;
    let rest = rest.strip_suffix(' ')?;
    let (size, count) = rest.rsplit_once(" · ")?;
    if size.is_empty() || count.is_empty() || !count.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }

    Some(ParsedCard {
        id,
        name,
        size: size.to_string(),
        chunks: count.parse().ok()?,
        created_at,
        note,
        encrypted,
        hint,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn card_round_trip() {
        let caption = manifest_caption(&Card {
            id: "telstore-20260905-7f3a91",
            name: "data\n.tar",
            size: 21 * 1024 * 1024 * 1024,
            chunks: 12,
            created_at: "2026-09-05T10:11:12.000Z",
            note: Some("march"),
            encrypted: true,
            hint: Some("the usual"),
        });
        assert_eq!(
            caption,
            "📄 data .tar\n💾 21.0 GB · 12 chunks\n🆔 telstore-20260905-7f3a91\n📅 2026-09-05 10:11 UTC\n📝 march\n🔒 encrypted\n💡 the usual\n\n↩ telstore restore telstore-20260905-7f3a91\n#telstore"
        );
        let card = parse_manifest_caption(&caption).unwrap();
        assert_eq!(card.size, "21.0 GB");
        assert_eq!(card.chunks, 12);
        assert!(card.encrypted);
        assert_eq!(card.hint.as_deref(), Some("the usual"));
        assert!(parse_manifest_caption("📄 x").is_none());
    }

    #[test]
    fn hints_and_notes() {
        assert_eq!(terminal_safe("a\x1b[2Jb\tc"), "a[2Jb c");
        assert!(parse_hint(Some("my Secret pw"), Some("secret")).is_err());
        assert_eq!(parse_hint(Some("   "), None).unwrap(), None);
        assert!(parse_note(Some("  ")).is_err());
        assert_eq!(parse_note(Some(" a\n b ")).unwrap().as_deref(), Some("a b"));
    }
}
