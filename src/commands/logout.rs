//! logout: removes the session stored on this machine and keeps what the next login can reuse.

use anyhow::Result;

use crate::commands::Deps;
use crate::commands::status::truthy;
use crate::config::{clear_session, load_config};

/// The same fact in both cases — the session outlives this machine — but not the same sentence
/// about what is left: a sealed session carried the api_id and api_hash inside it.
pub async fn run_logout(deps: &Deps) -> Result<()> {
    let sealed = truthy(load_config(&deps.config_dir)?.get("sealed"));

    clear_session(&deps.config_dir)?;

    deps.log(if sealed {
        "Removed the sealed session stored on this machine. The api_id and api_hash were inside it, so they are \
         gone with it; the destination is kept."
    } else {
        "Removed the session stored on this machine. api_id, api_hash and the destination are kept."
    });
    deps.log(
        "Note: this only deletes the local copy — the session is still alive on Telegram's side. To revoke access \
         for good, open Telegram → Settings → Devices (Active sessions) and terminate that session.",
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::test_deps;
    use crate::config::save_config;
    use crate::fake::FakeTelegram;
    use serde_json::{Value, json};

    fn dir(n: u32) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("telstore-logout-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn save(dir: &std::path::Path, value: Value) {
        let Value::Object(map) = value else {
            unreachable!()
        };
        save_config(&map, dir).unwrap();
    }

    #[tokio::test]
    async fn clears_the_session_and_keeps_the_settings() {
        let dir = dir(1);
        save(
            &dir,
            json!({"session": "s", "apiId": 1, "apiHash": "h", "settings": {"chat": "me"}}),
        );
        let (deps, captured) = test_deps(dir.clone(), FakeTelegram::new().client(), vec![]);
        run_logout(&deps).await.unwrap();
        assert_eq!(
            Value::Object(load_config(&dir).unwrap()),
            json!({"apiId": 1, "apiHash": "h", "settings": {"chat": "me"}})
        );
        assert!(
            captured
                .out()
                .contains("api_id, api_hash and the destination are kept")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_sealed_session_does_not_claim_the_api_hash_was_kept() {
        let dir = dir(2);
        save(
            &dir,
            json!({"sealed": "tls1.abc", "settings": {"chat": "me"}}),
        );
        let (deps, captured) = test_deps(dir.clone(), FakeTelegram::new().client(), vec![]);
        run_logout(&deps).await.unwrap();
        assert_eq!(
            Value::Object(load_config(&dir).unwrap()),
            json!({"settings": {"chat": "me"}})
        );
        let text = captured.out();
        assert!(
            !text.contains("api_id, api_hash and the destination are kept"),
            "{text}"
        );
        assert!(
            text.contains("api_hash were inside it, so they are gone")
                && text.contains("Settings → Devices"),
            "{text}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
