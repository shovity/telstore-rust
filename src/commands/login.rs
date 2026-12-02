//! login: either the interactive sign-in (api_id, api_hash, phone, code, two-step password)
//! straight through grammers, or `--token`, which logs in with a token `telstore token`
//! printed on another machine.

use anyhow::{Result, bail};
use grammers_client::session::SessionData;
use grammers_client::{InvocationError, SignInError, tl};
use serde_json::{Map, Value};

use crate::commands::Deps;
use crate::commands::status::truthy;
use crate::config::{Config, display, load_config, save_config, stored_settings};
use crate::js::value_string;
use crate::session::export_session;
use crate::settings::{Overrides, js_number, known_settings, resolve_settings};
use crate::telegram::{Real, invocation, start_pool};
use crate::text::normalize_chat_target;
use crate::tg::{Me, RpcFailure, Telegram, close_quietly};
use crate::token::{decode_token, is_sealed_token};

const LOGIN_ERROR_MESSAGES: [(&str, &str); 5] = [
    ("PHONE_NUMBER_INVALID", "invalid phone number"),
    ("PHONE_CODE_INVALID", "wrong verification code"),
    ("PHONE_CODE_EXPIRED", "verification code expired"),
    ("PASSWORD_HASH_INVALID", "wrong two-step password"),
    ("FLOOD_WAIT", "rate limited by Telegram, need to wait"),
];

/// A login error in words, with Telegram's own code kept beside them.
pub fn describe_login_error(message: &str) -> String {
    match LOGIN_ERROR_MESSAGES
        .iter()
        .find(|(code, _)| message.starts_with(code))
    {
        Some((_, description)) => format!("{description} ({message})"),
        None => message.to_string(),
    }
}

/// The text a login error is described from: Telegram's error name (`FLOOD_WAIT_30`) where
/// there is one.
fn invocation_text(err: InvocationError) -> String {
    let err = invocation(err);
    match err.downcast_ref::<RpcFailure>() {
        Some(rpc) => rpc.message(),
        None => err.to_string(),
    }
}

/// A token on the command line stays in shell history and in `ps`; it is never silently ignored.
pub fn refuse_arguments(args: &[String]) -> Result<()> {
    if args.is_empty() {
        return Ok(());
    }

    bail!(
        "login takes no arguments. A session token is pasted at a prompt, never written on the command line — \
         there it stays in this machine's shell history and is visible in \"ps\" for as long as the command \
         runs. Run \"telstore login --token\" and paste it when asked."
    );
}

fn logged_in_as(me: &Me) -> String {
    format!("\nLogged in as {}.", me.short_name())
}

/// What `--token` writes: the blob exactly as it arrived when it is sealed (the session never
/// exists on this disk in a readable form), the ordinary plain shape when it is not. Built
/// fresh rather than merged, so a config never holds both; only settings carry over.
pub fn token_config(
    existing: &Config,
    token: &str,
    sealed: bool,
    bundle: &crate::token::Bundle,
) -> Config {
    let mut next = Map::new();
    if sealed {
        next.insert("sealed".into(), Value::from(token));
    } else {
        next.insert("apiId".into(), Value::from(bundle.api_id));
        next.insert("apiHash".into(), Value::from(bundle.api_hash.clone()));
        next.insert("session".into(), Value::from(bundle.session.clone()));
    }

    let mut settings = stored_settings(existing);
    for (key, value) in known_settings(&bundle.settings.clone().unwrap_or_default()) {
        settings.insert(key, value);
    }
    if !settings.is_empty() {
        next.insert("settings".into(), Value::Object(settings));
    }
    next
}

/// Logging in with a token. The session is checked against Telegram through `deps.connect`
/// (given the plain account, so it never asks for a passphrase again) before anything is written.
async fn login_with_token(verbose: bool, deps: &Deps) -> Result<()> {
    let token = (deps.ask_secret)("Session token: ")?.trim().to_string();
    let passphrase = if is_sealed_token(&token) {
        (deps.ask_secret)("Passphrase for the token: ")?
    } else {
        String::new()
    };

    // Opened now, so a wrong passphrase is a sentence here rather than a failure twenty minutes
    // into a restore.
    let bundle = decode_token(&token, &passphrase)?;

    // A token says what the session was; only Telegram can say whether it is still alive.
    let mut account = Map::new();
    account.insert("apiId".into(), Value::from(bundle.api_id));
    account.insert("apiHash".into(), Value::from(bundle.api_hash.clone()));
    account.insert("session".into(), Value::from(bundle.session.clone()));
    let client = deps.connect(&account, verbose).await?;
    let me = client.me().await;
    close_quietly(&*client).await;
    let me = me?;

    let config = load_config(&deps.config_dir)?;
    save_config(
        &token_config(&config, &token, !passphrase.is_empty(), &bundle),
        &deps.config_dir,
    )?;

    deps.log(&logged_in_as(&me));

    let file = format!("{}/config.json", display(&deps.config_dir));
    if passphrase.is_empty() {
        deps.log(&format!(
            "Config saved to {file}. This token had no passphrase, so the session is stored here in plain text, \
             exactly as an ordinary login would store it."
        ));
    } else {
        deps.log(&format!(
            "Config saved to {file}, with the session sealed behind your passphrase. Every command that talks \
             to Telegram will ask for it."
        ));
    }
    Ok(())
}

pub async fn run_login(args: &[String], token: bool, verbose: bool, deps: &Deps) -> Result<()> {
    refuse_arguments(args)?;

    if token {
        return login_with_token(verbose, deps).await;
    }

    let config = load_config(&deps.config_dir)?;
    let stored_chat = stored_settings(&config)
        .get("chat")
        .filter(|c| truthy(Some(c)))
        .map(value_string);
    // Read for the same refusal the original makes: a stored setting that will not parse stops here.
    let loud =
        verbose || resolve_settings(&Overrides::default(), &config, "the config file")?.verbose;
    crate::telegram::enable_logs(loud);

    deps.log("You need your own api_id and api_hash. Get them at https://my.telegram.org → API development tools.\n");

    let stored_api_id = config.get("apiId").filter(|v| truthy(Some(v)));
    let api_id_question = match stored_api_id {
        Some(id) => format!("api_id [{}]: ", value_string(id)),
        None => "api_id: ".into(),
    };
    let api_id_answer = (deps.ask)(&api_id_question)?.trim().to_string();

    if !api_id_answer.is_empty() && !api_id_answer.chars().all(|c| c.is_ascii_digit()) {
        bail!("api_id must be an integer.");
    }

    let api_id: Option<Value> = if api_id_answer.is_empty() {
        config.get("apiId").cloned()
    } else {
        Some(crate::js::json_number(js_number(&api_id_answer)))
    };

    let stored_api_hash = config.get("apiHash").filter(|v| truthy(Some(v)));
    let api_hash_question = if stored_api_hash.is_some() {
        "api_hash [keep current]: "
    } else {
        "api_hash: "
    };
    let api_hash_answer = (deps.ask)(api_hash_question)?;
    let api_hash: Option<Value> = if api_hash_answer.is_empty() {
        config.get("apiHash").cloned()
    } else {
        Some(Value::from(api_hash_answer))
    };

    let (Some(api_id), Some(api_hash)) = (
        api_id.filter(|v| truthy(Some(v))),
        api_hash.filter(|v| truthy(Some(v))),
    ) else {
        bail!("Missing api_id or api_hash.");
    };

    let id = js_number(&value_string(&api_id));
    if !(id >= 1.0 && id <= i32::MAX as f64 && id == id.trunc()) {
        bail!("api_id must be an integer.");
    }
    let hash = value_string(&api_hash);

    let (client, memory_session, runner) = start_pool(SessionData::default(), id as i32);
    let real = Real::new(client.clone(), runner);

    let signed_in = sign_in(&client, &hash, deps).await;
    let finished = match signed_in {
        Ok(()) => match real.me().await {
            Ok(me) => export_session(&*memory_session).map(|session| (me, session)),
            Err(err) => Err(err),
        },
        Err(err) => Err(err),
    };
    // Put down for good before the destination question, so nothing prints over it.
    real.disconnect().await;
    let (me, session) = finished?;

    let chat_question = format!(
        "Which chat should backups go to? (@username, -100..., or me){}, Enter to skip: ",
        stored_chat.map(|c| format!(" [{c}]")).unwrap_or_default()
    );
    let chat_answer = (deps.ask)(&chat_question)?.trim().to_string();

    let mut next = config.clone();
    next.insert("apiId".into(), api_id);
    next.insert("apiHash".into(), api_hash);
    next.insert("session".into(), Value::from(session));

    if !chat_answer.is_empty() {
        // Stored as a string here, as the original login does.
        let mut settings = stored_settings(&config);
        settings.insert(
            "chat".into(),
            Value::from(normalize_chat_target(&chat_answer)?),
        );
        next.insert("settings".into(), Value::Object(settings));
    }

    save_config(&next, &deps.config_dir)?;

    deps.log(&logged_in_as(&me));
    deps.log(&format!(
        "Config saved to {}/config.json",
        display(&deps.config_dir)
    ));
    Ok(())
}

fn login_failed(deps: &Deps, message: &str) {
    deps.err(&format!(
        "Login failed: {}\n",
        describe_login_error(message)
    ));
}

/// The sign-in conversation. Like the original's start loop, every failure is said and the
/// same question asked again: the phone until a code is sent, the code until it signs in, the
/// two-step password until it is accepted.
async fn sign_in(client: &grammers_client::Client, api_hash: &str, deps: &Deps) -> Result<()> {
    let login_token = loop {
        let phone = (deps.ask)("Phone number (e.g. +1...): ")?;
        match client.request_login_code(&phone, api_hash).await {
            Ok(token) => break token,
            Err(err) => login_failed(deps, &invocation_text(err)),
        }
    };

    let password_token = loop {
        let code = (deps.ask)("Verification code Telegram just sent: ")?;
        if code.is_empty() {
            login_failed(deps, "Code is empty");
            continue;
        }
        match client.sign_in(&login_token, &code).await {
            Ok(_) => return Ok(()),
            Err(SignInError::PasswordRequired(token)) => break token,
            // grammers folds every PHONE_CODE_* answer into this one.
            Err(SignInError::InvalidCode) => login_failed(deps, "PHONE_CODE_INVALID"),
            Err(SignInError::SignUpRequired) => bail!(
                "This phone number has no Telegram account yet. Sign up with an official Telegram app first, \
                 then log in here."
            ),
            Err(SignInError::InvalidPassword(_)) => login_failed(deps, "PASSWORD_HASH_INVALID"),
            Err(SignInError::Other(err)) => login_failed(deps, &invocation_text(err)),
        }
    };

    let mut password_token = Some(password_token);
    loop {
        // Fresh SRP parameters for every attempt after the first, as the original fetched them.
        let token = match password_token.take() {
            Some(token) => token,
            None => match client.invoke(&tl::functions::account::GetPassword {}).await {
                Ok(tl::enums::account::Password::Password(password)) => {
                    grammers_client::client::PasswordToken::new(password)
                }
                Err(err) => {
                    login_failed(deps, &invocation_text(err));
                    continue;
                }
            },
        };

        let password = (deps.ask_secret)("Two-step password (leave blank if not enabled): ")?;
        if password.is_empty() {
            login_failed(deps, "Password is empty");
            password_token = Some(token);
            continue;
        }

        match client.check_password(token, password.as_bytes()).await {
            Ok(_) => return Ok(()),
            Err(SignInError::InvalidPassword(_)) => login_failed(deps, "PASSWORD_HASH_INVALID"),
            Err(SignInError::Other(err)) => login_failed(deps, &invocation_text(err)),
            Err(other) => login_failed(deps, &other.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{Captured, test_deps};
    use crate::fake::FakeTelegram;
    use crate::token::encode_token;
    use serde_json::json;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir() -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("telstore-login-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn bundle() -> Value {
        json!({"apiId": 123456, "apiHash": "0123456789abcdef", "session": "1BQANOTEuMTA4LjU2", "settings": {"chat": "@backups", "junk": 1}})
    }

    async fn run(
        dir: &std::path::Path,
        fake: &FakeTelegram,
        answers: &[&str],
    ) -> (Result<()>, Captured) {
        let (deps, captured) = test_deps(
            dir.to_path_buf(),
            fake.client(),
            answers.iter().map(|s| s.to_string()).collect(),
        );
        (run_login(&[], true, false, &deps).await, captured)
    }

    #[test]
    fn describes_login_errors() {
        assert_eq!(
            describe_login_error("PHONE_NUMBER_INVALID"),
            "invalid phone number (PHONE_NUMBER_INVALID)"
        );
        assert_eq!(
            describe_login_error("PHONE_CODE_INVALID"),
            "wrong verification code (PHONE_CODE_INVALID)"
        );
        assert_eq!(
            describe_login_error("PHONE_CODE_EXPIRED"),
            "verification code expired (PHONE_CODE_EXPIRED)"
        );
        assert_eq!(
            describe_login_error("PASSWORD_HASH_INVALID"),
            "wrong two-step password (PASSWORD_HASH_INVALID)"
        );
        assert_eq!(
            describe_login_error("FLOOD_WAIT_30"),
            "rate limited by Telegram, need to wait (FLOOD_WAIT_30)"
        );
        assert_eq!(
            describe_login_error("SOME_UNKNOWN_ERROR"),
            "SOME_UNKNOWN_ERROR"
        );
    }

    #[tokio::test]
    async fn refuses_a_token_on_the_command_line() {
        let (deps, _) = test_deps(temp_dir(), FakeTelegram::new().client(), vec![]);
        let err = run_login(&["tls1.abc".into()], true, false, &deps)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("shell history"), "{err}");
        assert!(refuse_arguments(&[]).is_ok());
    }

    #[tokio::test]
    async fn a_sealed_token_leaves_no_readable_session_on_disk() {
        let dir = temp_dir();
        let token = encode_token(&bundle(), "a passphrase").unwrap();
        let fake = FakeTelegram::new();
        let (result, captured) = run(&dir, &fake, &[&token, "a passphrase"]).await;
        result.unwrap();

        let written = std::fs::read_to_string(dir.join("config.json")).unwrap();
        assert!(
            !written.contains("1BQANOTEuMTA4LjU2") && !written.contains("0123456789abcdef"),
            "{written}"
        );
        let config: Value = serde_json::from_str(&written).unwrap();
        assert_eq!(
            config,
            json!({"sealed": token, "settings": {"chat": "@backups"}})
        );
        assert!(fake.state.lock().unwrap().disconnected);
        assert!(captured.out().contains("\nLogged in as @tester."));
        assert!(
            captured
                .out()
                .contains("with the session sealed behind your passphrase")
        );
    }

    #[tokio::test]
    async fn a_plain_token_writes_the_ordinary_shape() {
        let dir = temp_dir();
        let token = encode_token(&bundle(), "").unwrap();
        let (result, _) = run(&dir, &FakeTelegram::new(), &[&token]).await;
        result.unwrap();
        let config = Value::Object(load_config(&dir).unwrap());
        assert_eq!(
            config,
            json!({"apiId": 123456, "apiHash": "0123456789abcdef", "session": "1BQANOTEuMTA4LjU2", "settings": {"chat": "@backups"}})
        );
    }

    #[tokio::test]
    async fn a_wrong_passphrase_or_a_dead_session_writes_nothing() {
        let dir = temp_dir();
        let token = encode_token(&bundle(), "a passphrase").unwrap();
        let (result, _) = run(&dir, &FakeTelegram::new(), &[&token, "the wrong one"]).await;
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Could not open the session token")
        );
        assert!(load_config(&dir).unwrap().is_empty());

        let (mut deps, _) = test_deps(
            dir.clone(),
            FakeTelegram::new().client(),
            vec![token.clone(), "a passphrase".into()],
        );
        deps.connect = Arc::new(|_, _| {
            Box::pin(async { anyhow::bail!("Session expired — run \"telstore login\".") })
        });
        let err = run_login(&[], true, false, &deps)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Session expired"), "{err}");
        assert!(load_config(&dir).unwrap().is_empty());

        let fake = FakeTelegram::new();
        fake.fail("me", anyhow::anyhow!("AUTH_KEY_UNREGISTERED"));
        let (result, _) = run(&dir, &fake, &[&token, "a passphrase"]).await;
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("AUTH_KEY_UNREGISTERED")
        );
        assert!(fake.state.lock().unwrap().disconnected);
        assert!(load_config(&dir).unwrap().is_empty());
    }

    #[test]
    fn token_config_keeps_existing_settings_and_never_both_sessions() {
        let existing: Config = serde_json::from_value(
            json!({"session": "old", "apiId": 1, "apiHash": "x", "settings": {"limit": 5}}),
        )
        .unwrap();
        let decoded = decode_token(&encode_token(&bundle(), "").unwrap(), "").unwrap();
        let next = token_config(&existing, "tls1.blob", true, &decoded);
        assert_eq!(
            Value::Object(next),
            json!({"sealed": "tls1.blob", "settings": {"limit": 5, "chat": "@backups"}})
        );
    }
}
