//! Asking for the password of an encrypted backup, and opening one with it.

use anyhow::{Result, bail};

use crate::caption::{parse_hint, terminal_safe};
use crate::cipher::{Opened, open_manifest};
use crate::manifest::Manifest;
use crate::prompt::{Out, ask_on, ask_secret_on, stdin_is_tty};

pub const PASSWORD_ATTEMPTS: u32 = 3;

const NO_TERMINAL_UPLOAD: &str = "--encrypt needs a terminal to type the password in, and there is none here. Run \
                                  the upload where you can type it; telstore does not read a password from \
                                  anywhere else.";

pub struct NewPassword {
    pub password: String,
    pub hint: Option<String>,
}

/// On stderr, so a stdout someone redirected still carries only what telstore reports.
pub fn ask_new_password() -> Result<NewPassword> {
    if !stdin_is_tty() {
        bail!(NO_TERMINAL_UPLOAD);
    }

    let password = ask_secret_on(Out::Stderr, "Password: ")?;

    if password.is_empty() {
        bail!("The password is empty. An encrypted backup needs one — run again and type it.");
    }

    let again = ask_secret_on(Out::Stderr, "Password again: ")?;

    if again != password {
        bail!(
            "The two passwords are different, so telstore does not know which one you meant. Nothing was sent \
             — run again."
        );
    }

    let hint = parse_hint(
        Some(&ask_on(
            Out::Stderr,
            "Hint (optional, shown in the chat as plain text): ",
        )?),
        Some(&password),
    )?;

    Ok(NewPassword { password, hint })
}

pub fn ask_password(question: &str) -> Result<String> {
    crate::prompt::read_secret(question)
}

pub struct Unlocked {
    pub opened: Opened,
    pub password: String,
}

pub struct UnlockOptions<'a> {
    pub ask: &'a dyn Fn(&str) -> Result<String>,
    pub interactive: bool,
    pub say: &'a dyn Fn(&str),
}

/// Opens an encrypted manifest or says why it cannot. Passwords this run has already seen
/// work are tried first and silently.
pub fn unlock_manifest(
    manifest: &Manifest,
    options: &UnlockOptions,
    known: &mut Vec<String>,
) -> Result<Unlocked> {
    for password in known.iter() {
        if let Some(opened) = open_manifest(manifest, password)? {
            return Ok(Unlocked {
                opened,
                password: password.clone(),
            });
        }
    }

    if !options.interactive {
        bail!(
            "{} is encrypted, and there is no terminal here to type its password in. Run this where you can type \
             it; telstore does not read a password from anywhere else.",
            manifest.id()
        );
    }

    (options.say)(&format!("Backup {} is encrypted.", manifest.id()));

    let hint = manifest
        .enc
        .as_ref()
        .and_then(|e| e.hint.as_deref())
        .map(terminal_safe)
        .unwrap_or_default();

    if !hint.is_empty() {
        (options.say)(&format!("Hint   {hint}"));
    }

    for attempt in 1..=PASSWORD_ATTEMPTS {
        let password = (options.ask)("Password: ")?;
        let opened = if password.is_empty() {
            None
        } else {
            open_manifest(manifest, &password)?
        };

        if let Some(opened) = opened {
            known.push(password.clone());
            return Ok(Unlocked { opened, password });
        }

        if attempt < PASSWORD_ATTEMPTS {
            (options.say)("That password does not open it. Try again.");
        }
    }

    let mut message = format!(
        "Could not open {} after {PASSWORD_ATTEMPTS} attempts: either the password is wrong or the manifest was \
         altered. Encryption cannot tell those two apart, so telstore will not guess — check the password first.",
        manifest.id()
    );
    if !hint.is_empty() {
        message.push_str(
            " The hint shown comes from the chat and is only checked once the password opens the backup, so a hint \
             that does not help may itself have been altered.",
        );
    }
    bail!(message)
}

pub fn default_unlock_options<'a>(say: &'a dyn Fn(&str)) -> UnlockOptions<'a> {
    UnlockOptions {
        ask: &ask_password,
        interactive: stdin_is_tty(),
        say,
    }
}
