//! Questions on the terminal, some of whose answers must not stay on the screen.

use std::io::{BufRead, IsTerminal, Write};

use anyhow::{Result, bail};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use crate::js::len16;

pub const NO_TERMINAL: &str =
    "There is no terminal here to type a secret into. Run this where you can type it.";

/// What the line reads while a secret is being typed, capped to the line the question sits on.
pub fn mask_line(question: &str, length: usize, columns: usize) -> String {
    let columns = if columns == 0 { 80 } else { columns };
    let budget = (columns as i64 - len16(question) as i64 - 1).max(1) as usize;
    if length <= budget {
        return format!("{question}{}", "*".repeat(length));
    }
    format!("{question}{}\u{2026}", "*".repeat(budget))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Out {
    Stdout,
    Stderr,
}

fn say(out: Out, text: &str) {
    match out {
        Out::Stdout => {
            let mut o = std::io::stdout();
            let _ = o.write_all(text.as_bytes());
            let _ = o.flush();
        }
        Out::Stderr => {
            let mut o = std::io::stderr();
            let _ = o.write_all(text.as_bytes());
            let _ = o.flush();
        }
    }
}

pub fn stdin_is_tty() -> bool {
    std::io::stdin().is_terminal()
}

/// A plain question; the answer is the line typed, without its line ending. End of input
/// reads as an empty answer.
pub fn ask_on(out: Out, question: &str) -> Result<String> {
    say(out, question);
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    while line.ends_with('\n') || line.ends_with('\r') {
        line.pop();
    }
    Ok(line)
}

pub fn ask(question: &str) -> Result<String> {
    ask_on(Out::Stdout, question)
}

struct RawGuard;

impl Drop for RawGuard {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

/// A question whose answer is shown as asterisks. Refuses without a terminal: a secret read
/// from a pipe came from somewhere that kept a copy of it.
pub fn ask_secret_on(out: Out, question: &str) -> Result<String> {
    if !stdin_is_tty() {
        bail!(NO_TERMINAL);
    }

    say(out, question);
    let mut line = String::new();
    let mut drawn = question.to_string();

    let result = {
        crossterm::terminal::enable_raw_mode()?;
        let _guard = RawGuard;
        loop {
            let event = crossterm::event::read()?;
            let Event::Key(KeyEvent {
                code,
                modifiers,
                kind,
                ..
            }) = event
            else {
                if let Event::Paste(text) = event {
                    line.push_str(&text);
                } else {
                    continue;
                }
                redraw(out, question, &line, &mut drawn);
                continue;
            };
            if kind == KeyEventKind::Release {
                continue;
            }
            let ctrl = modifiers.contains(KeyModifiers::CONTROL);
            match code {
                KeyCode::Char('c') if ctrl => break None,
                KeyCode::Char('d') if ctrl => {
                    if line.is_empty() {
                        break Some(line.clone());
                    }
                }
                KeyCode::Char('u') if ctrl => line.clear(),
                // Typed ahead of the prompt, a line ending reaches the raw terminal as a bare
                // newline, which reads as Ctrl-J; readline takes it as Enter, and so does this.
                KeyCode::Char('j' | 'm') if ctrl => break Some(line.clone()),
                KeyCode::Char('\n' | '\r') => break Some(line.clone()),
                KeyCode::Char(c) if !ctrl => line.push(c),
                KeyCode::Backspace => {
                    line.pop();
                }
                KeyCode::Enter => break Some(line.clone()),
                _ => {}
            }
            redraw(out, question, &line, &mut drawn);
        }
    };

    say(out, "\n");

    match result {
        Some(answer) => Ok(answer),
        None => {
            // Ctrl-C while the terminal was raw arrives as a key rather than a signal; it is
            // handed to the same handler a signal would have reached.
            crate::interrupt::handle_sigint();
            bail!("Interrupted.")
        }
    }
}

fn redraw(out: Out, question: &str, line: &str, drawn: &mut String) {
    let columns = crossterm::terminal::size()
        .map(|(c, _)| c as usize)
        .unwrap_or(80);
    let next = mask_line(question, len16(line), columns);
    if next == *drawn {
        return;
    }
    *drawn = next.clone();
    say(out, &format!("\x1b[2K\r{next}"));
}

pub fn ask_secret(question: &str) -> Result<String> {
    ask_secret_on(Out::Stdout, question)
}

/// The single-question case: on stderr, so a redirected stdout still carries one thing.
pub fn read_secret(question: &str) -> Result<String> {
    ask_secret_on(Out::Stderr, question)
}

/// Anything but a yes is a no.
pub fn ask_confirm(question: &str) -> Result<bool> {
    let answer = ask(question)?;
    Ok(crate::js::js_trim(&answer)
        .chars()
        .next()
        .is_some_and(|c| c == 'y' || c == 'Y'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_within_the_line() {
        assert_eq!(mask_line("Password: ", 3, 80), "Password: ***");
        assert_eq!(mask_line("Pw: ", 10, 10), "Pw: *****\u{2026}");
        assert_eq!(mask_line("0123456789", 5, 5), "0123456789*\u{2026}");
    }
}
