//! A session token: this machine's Telegram login written down so another machine can use it.
//! Two formats, told apart by the prefix: `tls1.` sealed behind a passphrase (AES-256-GCM over
//! a scrypt key), `tls0.` plain, which says on its face that anyone who reads it can use it.

use anyhow::{Result, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Map, Value};

use crate::cipher::{gcm_open, gcm_seal, random_bytes, scrypt_key};
use crate::js::{describe_kind, safe_integer, stringify};

pub const TOKEN_PREFIX_SEALED: &str = "tls1.";
pub const TOKEN_PREFIX_PLAIN: &str = "tls0.";

const SALT_BYTES: usize = 16;
const IV_BYTES: usize = 12;
const TAG_BYTES: usize = 16;
const OVERHEAD: usize = SALT_BYTES + IV_BYTES + TAG_BYTES;

const MAKE_ONE: &str =
    "Make a new one with \"telstore token\" on the machine you are logged in on.";

/// Whitespace is the one damage repaired rather than refused: a chat client wrapping the line
/// is the likeliest thing to happen to a token.
fn tidy(token: &str) -> String {
    token
        .chars()
        .filter(|c| !crate::js::is_js_space(*c))
        .collect()
}

pub fn is_sealed_token(text: &str) -> bool {
    tidy(text).starts_with(TOKEN_PREFIX_SEALED)
}

/// The three fields a login needs, plus the settings that travelled with them.
#[derive(Debug, Clone)]
pub struct Bundle {
    pub api_id: i64,
    pub api_hash: String,
    pub session: String,
    pub settings: Option<Map<String, Value>>,
}

impl Bundle {
    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("apiId".into(), Value::from(self.api_id));
        map.insert("apiHash".into(), Value::from(self.api_hash.clone()));
        map.insert("session".into(), Value::from(self.session.clone()));
        if let Some(settings) = &self.settings {
            map.insert("settings".into(), Value::Object(settings.clone()));
        }
        Value::Object(map)
    }
}

/// A token is untrusted input in the same category as a manifest or a state file.
pub fn check_token_bundle(bundle: &Value) -> Result<Bundle> {
    let Value::Object(map) = bundle else {
        bail!(
            "The session token holds {}, not an account. {MAKE_ONE}",
            describe_kind(Some(bundle))
        );
    };

    let api_id = match safe_integer(map.get("apiId")) {
        Some(n) if n >= 1 => n,
        _ => bail!(
            "The session token gives {} as the api_id, which is not one. {MAKE_ONE}",
            stringify(map.get("apiId"))
        ),
    };

    let text = |field: &str| -> Result<String> {
        match map.get(field) {
            Some(Value::String(s)) if !s.is_empty() => Ok(s.clone()),
            _ => bail!("The session token is missing its {field}. {MAKE_ONE}"),
        }
    };
    let api_hash = text("apiHash")?;
    let session = text("session")?;

    let settings = match map.get("settings") {
        None => None,
        Some(Value::Object(s)) => Some(s.clone()),
        Some(other) => bail!(
            "\"settings\" in the session token holds {}, not a group of settings. {MAKE_ONE}",
            describe_kind(Some(other))
        ),
    };

    Ok(Bundle {
        api_id,
        api_hash,
        session,
        settings,
    })
}

pub fn encode_token(bundle: &Value, passphrase: &str) -> Result<String> {
    check_token_bundle(bundle)?;

    let json = serde_json::to_string(bundle)?;

    if passphrase.is_empty() {
        return Ok(format!(
            "{TOKEN_PREFIX_PLAIN}{}",
            URL_SAFE_NO_PAD.encode(json.as_bytes())
        ));
    }

    let salt = random_bytes::<SALT_BYTES>();
    let iv = random_bytes::<IV_BYTES>();
    let key = scrypt_key(passphrase, &salt);
    let (body, tag) = gcm_seal(&key, &iv, b"", json.as_bytes());

    let mut out = Vec::with_capacity(OVERHEAD + body.len());
    out.extend_from_slice(&salt);
    out.extend_from_slice(&iv);
    out.extend_from_slice(&tag);
    out.extend_from_slice(&body);

    Ok(format!(
        "{TOKEN_PREFIX_SEALED}{}",
        URL_SAFE_NO_PAD.encode(out)
    ))
}

fn split_token(token: &str) -> Result<(bool, String)> {
    let text = tidy(token);

    if let Some(rest) = text.strip_prefix(TOKEN_PREFIX_SEALED) {
        return Ok((true, rest.to_string()));
    }
    if let Some(rest) = text.strip_prefix(TOKEN_PREFIX_PLAIN) {
        return Ok((false, rest.to_string()));
    }

    // `^([a-z]+\d+)\.`
    if let Some((head, _)) = text.split_once('.') {
        let letters = head.trim_end_matches(|c: char| c.is_ascii_digit());
        let digits = &head[letters.len()..];
        if !letters.is_empty()
            && !digits.is_empty()
            && letters.chars().all(|c| c.is_ascii_lowercase())
        {
            bail!(
                "This session token is in format \"{head}\", which this telstore does not know (it reads \
                 \"tls1\" and \"tls0\"). Upgrade telstore, or make a new token with the version you have."
            );
        }
    }

    bail!(
        "That does not look like a session token: one starts with \"{TOKEN_PREFIX_SEALED}\" or \
         \"{TOKEN_PREFIX_PLAIN}\". {MAKE_ONE}"
    );
}

/// Strict base64url: a stray character is a damaged token, said as such, rather than a wrong
/// passphrase reported after the tag fails.
fn body_bytes(encoded: &str) -> Result<Vec<u8>> {
    let trimmed = encoded.trim_end_matches('=');
    let damaged = || {
        anyhow::anyhow!(
            "The session token has characters that do not belong to one — it was probably truncated or \
             altered on the way here. Copy it again, whole."
        )
    };
    if trimmed.len() % 4 == 1 {
        return Err(damaged());
    }
    let bytes = base64::engine::GeneralPurpose::new(
        &base64::alphabet::URL_SAFE,
        base64::engine::GeneralPurposeConfig::new()
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::RequireNone)
            .with_decode_allow_trailing_bits(true),
    )
    .decode(trimmed)
    .map_err(|_| damaged())?;
    if URL_SAFE_NO_PAD.encode(&bytes) != trimmed {
        return Err(damaged());
    }
    Ok(bytes)
}

fn read_json(bytes: &[u8]) -> Result<Value> {
    serde_json::from_slice(bytes).map_err(|err| {
        anyhow::anyhow!(
            "The session token opened, but what is inside it is not what telstore writes ({err}). {MAKE_ONE}"
        )
    })
}

pub fn decode_token(token: &str, passphrase: &str) -> Result<Bundle> {
    let (sealed, encoded) = split_token(token)?;
    let bytes = body_bytes(&encoded)?;

    if !sealed {
        return check_token_bundle(&read_json(&bytes)?);
    }

    if passphrase.is_empty() {
        bail!(
            "This session token is protected by a passphrase, and none was given. Run the command again \
             where you can type it."
        );
    }

    if bytes.len() <= OVERHEAD {
        bail!(
            "The session token is too short to be one: it carries {} bytes and the salt, nonce and tag alone \
             need {OVERHEAD}. Copy it again, whole.",
            bytes.len()
        );
    }

    let key = scrypt_key(passphrase, &bytes[..SALT_BYTES]);
    let Some(json) = gcm_open(
        &key,
        &bytes[SALT_BYTES..SALT_BYTES + IV_BYTES],
        &bytes[SALT_BYTES + IV_BYTES..OVERHEAD],
        b"",
        &bytes[OVERHEAD..],
    ) else {
        bail!(
            "Could not open the session token: either the passphrase is wrong or the token was altered on the \
             way here. Encryption cannot tell those two apart, so telstore will not guess — check the \
             passphrase first, then copy the token again, whole."
        );
    };

    check_token_bundle(&read_json(&json)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn round_trips_both_formats() {
        let bundle =
            json!({"apiId": 12, "apiHash": "abc", "session": "1xyz", "settings": {"chat": "me"}});
        let plain = encode_token(&bundle, "").unwrap();
        assert!(plain.starts_with("tls0."));
        assert_eq!(decode_token(&plain, "").unwrap().api_hash, "abc");

        let sealed = encode_token(&bundle, "correct horse").unwrap();
        assert!(is_sealed_token(&format!("  {sealed}\n")));
        let wrapped = format!("{}\n{}", &sealed[..20], &sealed[20..]);
        assert_eq!(decode_token(&wrapped, "correct horse").unwrap().api_id, 12);
        assert!(
            decode_token(&sealed, "wrong")
                .unwrap_err()
                .to_string()
                .contains("either the passphrase")
        );
        assert!(
            decode_token(&format!("{sealed}\""), "x")
                .unwrap_err()
                .to_string()
                .contains("characters")
        );
        assert!(
            decode_token("tls9.abc", "x")
                .unwrap_err()
                .to_string()
                .contains("format \"tls9\"")
        );
        assert!(
            decode_token("hello", "x")
                .unwrap_err()
                .to_string()
                .contains("does not look")
        );
    }

    #[test]
    fn checks_the_bundle() {
        assert!(
            check_token_bundle(&json!({"apiId": "1", "apiHash": "a", "session": "s"})).is_err()
        );
        assert!(check_token_bundle(&json!({"apiId": 1, "apiHash": "", "session": "s"})).is_err());
        assert!(
            check_token_bundle(
                &json!({"apiId": 1, "apiHash": "a", "session": "s", "settings": []})
            )
            .is_err()
        );
    }
}
