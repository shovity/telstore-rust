//! token: prints this machine's session as a token another machine can log in with. The token
//! alone goes to stdout (so it can be piped into a QR encoder); every word goes to stderr.

use anyhow::{Result, bail};
use serde_json::{Map, Value};

use crate::cli::Options;
use crate::commands::Deps;
use crate::commands::status::truthy;
use crate::config::{load_config, stored_settings};
use crate::js::len16;
use crate::session::{assert_logged_in, unlock_config};
use crate::settings::known_settings;
use crate::token::encode_token;

/// Short enough to be worked through offline faster than scrypt slows it down. A warning, not
/// a rule: a length minimum mostly teaches people to append digits.
const SHORT_PASSPHRASE: usize = 12;

pub async fn run_token(_args: &[String], _options: &Options, deps: &Deps) -> Result<()> {
    let config = load_config(&deps.config_dir)?;

    // Before anything is asked for: nobody should invent a passphrase for an account that is not there.
    assert_logged_in(&config)?;

    let read_secret = |question: &str| (deps.read_secret)(question);

    // A sealed session is opened first; a plain one is carried exactly as stored.
    let mut bundle = Map::new();
    if truthy(config.get("sealed")) {
        let account = unlock_config(&config, &read_secret)?;
        bundle.insert("apiId".into(), Value::from(account.api_id));
        bundle.insert("apiHash".into(), Value::from(account.api_hash));
        bundle.insert("session".into(), Value::from(account.session));
    } else {
        for key in ["apiId", "apiHash", "session"] {
            if let Some(value) = config.get(key) {
                bundle.insert(key.into(), value.clone());
            }
        }
    }

    let passphrase = read_secret("Passphrase to protect the token: ")?;
    let again = read_secret("Repeat it: ")?;

    if passphrase != again {
        bail!("The two passphrases are different. Nothing was printed — run the command again.");
    }

    if passphrase.is_empty() {
        deps.err(
            "This token has no passphrase, so anyone who reads it can use your Telegram account. Do not send it \
             through anything that keeps a copy.\n",
        );
    } else if len16(&passphrase) < SHORT_PASSPHRASE {
        deps.err(&format!(
            "That passphrase is {} characters. Whoever holds the token can try passphrases offline as fast as their \
             hardware allows, and telstore can only make each attempt cost about half a second.\n",
            len16(&passphrase)
        ));
    }

    // The same fact logout states: telstore cannot take a token back.
    deps.err(
        "This token carries your Telegram session. telstore cannot take it back — as with logout, the session \
         stays alive on Telegram's side until you open Telegram → Settings → Devices (Active sessions) and \
         terminate it. It is about to be printed here, so it will sit in this terminal's scrollback until you \
         clear it.\n\n",
    );

    bundle.insert(
        "settings".into(),
        Value::Object(known_settings(&stored_settings(&config))),
    );

    // stdout carries the token and nothing else.
    deps.log(&encode_token(&Value::Object(bundle), &passphrase)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{Captured, test_deps};
    use crate::fake::FakeTelegram;
    use crate::token::{decode_token, is_sealed_token};
    use serde_json::json;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn workspace(config: Option<Value>) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("telstore-token-command-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        if let Some(config) = config {
            std::fs::write(dir.join("config.json"), config.to_string()).unwrap();
        }
        dir
    }

    fn account() -> Value {
        json!({"apiId": 123456, "apiHash": "0123456789abcdef", "session": "1BQANOTEu", "settings": {"chat": "@backups", "chnukSize": 5}})
    }

    async fn run(dir: PathBuf, answers: &[&str]) -> (Result<()>, Captured) {
        let (deps, captured) = test_deps(
            dir,
            FakeTelegram::new().client(),
            answers.iter().map(|s| s.to_string()).collect(),
        );
        (run_token(&[], &Options::default(), &deps).await, captured)
    }

    #[tokio::test]
    async fn refuses_without_a_login_and_on_different_passphrases() {
        let (result, _) = run(workspace(None), &["a", "a"]).await;
        assert!(result.unwrap_err().to_string().starts_with("Not logged in"));

        let (result, captured) =
            run(workspace(Some(account())), &["one thing", "another thing"]).await;
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("two passphrases are different")
        );
        assert_eq!(captured.out(), "");
    }

    #[tokio::test]
    async fn round_trips_through_decode_token() {
        let (result, captured) = run(
            workspace(Some(account())),
            &["correct horse battery", "correct horse battery"],
        )
        .await;
        result.unwrap();
        let out = captured.out();
        assert_eq!(out.lines().count(), 1);
        assert!(is_sealed_token(&out));
        let bundle = decode_token(out.trim(), "correct horse battery").unwrap();
        assert_eq!(bundle.session, "1BQANOTEu");
        assert_eq!(bundle.api_id, 123456);
        assert_eq!(
            bundle.settings,
            Some(json!({"chat": "@backups"}).as_object().unwrap().clone())
        );
        let err = captured.err();
        assert!(
            err.contains("Settings → Devices")
                && !err.contains("tls1.")
                && !err.contains("offline"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn warns_about_short_and_empty_passphrases() {
        let (result, captured) = run(workspace(Some(account())), &["short", "short"]).await;
        result.unwrap();
        assert!(is_sealed_token(&captured.out()));
        assert!(captured.err().contains("That passphrase is 5 characters."));

        let (result, captured) = run(workspace(Some(account())), &["", ""]).await;
        result.unwrap();
        assert!(!is_sealed_token(&captured.out()));
        assert_eq!(
            decode_token(captured.out().trim(), "").unwrap().session,
            "1BQANOTEu"
        );
        assert!(captured.err().contains("anyone who reads it"));
    }

    #[tokio::test]
    async fn a_sealed_session_is_opened_first() {
        let sealed = encode_token(
            &json!({"apiId": 123456, "apiHash": "h", "session": "1BQANOTEu"}),
            "the old one",
        )
        .unwrap();
        let (result, captured) = run(
            workspace(Some(json!({"sealed": sealed}))),
            &["the old one", "the new one", "the new one"],
        )
        .await;
        result.unwrap();
        assert_eq!(
            decode_token(captured.out().trim(), "the new one")
                .unwrap()
                .session,
            "1BQANOTEu"
        );
    }
}
