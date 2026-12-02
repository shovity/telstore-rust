//! How a stored config becomes the three things a connection needs, and the session string
//! format both builds store: GramJS's `StringSession`, so a login made by either works in the
//! other.

use std::net::{Ipv4Addr, SocketAddrV4};

use anyhow::{Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use grammers_client::session::SessionData;
use serde_json::Value;

use crate::config::Config;
use crate::token::decode_token;

const CURRENT_VERSION: char = '1';

pub struct Account {
    pub api_id: i32,
    pub api_hash: String,
    pub session: String,
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// Two shapes count as logged in: the ordinary one, and the sealed blob `login --token` leaves.
pub fn assert_logged_in(config: &Config) -> Result<()> {
    if truthy(config.get("sealed")) {
        return Ok(());
    }
    if !truthy(config.get("session"))
        || !truthy(config.get("apiId"))
        || !truthy(config.get("apiHash"))
    {
        bail!("Not logged in — run \"telstore login\" first.");
    }
    Ok(())
}

fn api_id_of(value: Option<&Value>) -> Result<i32> {
    let n = match value {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => crate::settings::js_number(s),
        _ => f64::NAN,
    };
    if n.is_finite() && n == n.trunc() && n >= 1.0 && n <= i32::MAX as f64 {
        Ok(n as i32)
    } else {
        Err(anyhow!(
            "The stored api_id {} is not one.",
            crate::js::stringify(value)
        ))
    }
}

/// Everything comes out of the sealed blob and nothing from around it: the fields beside it
/// on disk are editable by anyone who can reach the file.
pub fn unlock_config(
    config: &Config,
    read_secret: &dyn Fn(&str) -> Result<String>,
) -> Result<Account> {
    if let Some(Value::String(sealed)) = config.get("sealed").filter(|v| truthy(Some(v))) {
        let passphrase = read_secret("Passphrase for the stored session: ")?;
        let bundle = decode_token(sealed, &passphrase)?;
        return Ok(Account {
            api_id: api_id_of(Some(&Value::from(bundle.api_id)))?,
            api_hash: bundle.api_hash,
            session: bundle.session,
        });
    }

    Ok(Account {
        api_id: api_id_of(config.get("apiId"))?,
        api_hash: config
            .get("apiHash")
            .map(crate::js::value_string)
            .unwrap_or_default(),
        session: config
            .get("session")
            .map(crate::js::value_string)
            .unwrap_or_default(),
    })
}

/// A GramJS session string, taken apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StringSession {
    pub dc_id: u8,
    pub address: String,
    pub port: u16,
    pub auth_key: Vec<u8>,
}

pub fn decode_string_session(text: &str) -> Result<StringSession> {
    let invalid = || {
        anyhow!(
            "The stored session is not one telstore can read. Log in again with \"telstore login\"."
        )
    };
    let mut chars = text.chars();
    if chars.next() != Some(CURRENT_VERSION) {
        return Err(invalid());
    }
    let body = &text[1..];
    let bytes = crate::cipher::decode_base64_lenient(body);
    if bytes.is_empty() {
        return Err(invalid());
    }

    let dc_id = bytes[0];
    let mut at = 1;
    let take = |at: &mut usize, n: usize| -> Result<&[u8]> {
        let slice = bytes.get(*at..*at + n).ok_or_else(invalid)?;
        *at += n;
        Ok(slice)
    };

    let address = if body.len() == 352 {
        let ip = take(&mut at, 4)?;
        format!("{}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3])
    } else {
        let len = i16::from_be_bytes(take(&mut at, 2)?.try_into().unwrap());
        if len > 100 {
            at -= 2;
            let raw = take(&mut at, 16)?;
            std::net::Ipv6Addr::from(<[u8; 16]>::try_from(raw).unwrap()).to_string()
        } else {
            String::from_utf8_lossy(take(&mut at, len.max(0) as usize)?).into_owned()
        }
    };
    let port = i16::from_be_bytes(take(&mut at, 2)?.try_into().unwrap()) as u16;
    let auth_key = bytes[at..].to_vec();

    Ok(StringSession {
        dc_id,
        address,
        port,
        auth_key,
    })
}

pub fn encode_string_session(session: &StringSession) -> String {
    let mut out = vec![session.dc_id];
    out.extend_from_slice(&(session.address.len() as i16).to_be_bytes());
    out.extend_from_slice(session.address.as_bytes());
    out.extend_from_slice(&(session.port as i16).to_be_bytes());
    out.extend_from_slice(&session.auth_key);
    format!("{CURRENT_VERSION}{}", STANDARD.encode(out))
}

/// The grammers session a GramJS string stands for: the home datacenter, its address and its
/// key. The other datacenters keep their well-known addresses and get keys of their own on
/// first use.
pub fn session_data(text: &str) -> Result<SessionData> {
    let mut data = SessionData::default();
    if text.is_empty() {
        return Ok(data);
    }

    let parsed = decode_string_session(text)?;
    let key: [u8; 256] = parsed.auth_key.as_slice().try_into().map_err(|_| {
        anyhow!(
            "The stored session carries a key of {} bytes, not 256. Log in again.",
            parsed.auth_key.len()
        )
    })?;

    let dc_id = parsed.dc_id as i32;
    data.home_dc = dc_id;
    let option =
        data.dc_options
            .entry(dc_id)
            .or_insert_with(|| grammers_client::session::types::DcOption {
                id: dc_id,
                ipv4: SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, parsed.port),
                ipv6: std::net::SocketAddrV6::new(
                    std::net::Ipv6Addr::UNSPECIFIED,
                    parsed.port,
                    0,
                    0,
                ),
                auth_key: None,
            });
    if let Ok(ip) = parsed.address.parse::<Ipv4Addr>() {
        option.ipv4 = SocketAddrV4::new(ip, parsed.port);
    }
    option.auth_key = Some(key);
    Ok(data)
}

/// The GramJS string for a grammers session's home datacenter.
pub fn export_session<S: grammers_client::session::Session>(session: &S) -> Result<String> {
    let dc = session
        .home_dc_id()
        .map_err(|_| anyhow!("The session has no home datacenter."))?;
    let option = session
        .dc_option(dc)
        .map_err(|_| anyhow!("The session has no address for its home datacenter."))?
        .ok_or_else(|| anyhow!("The session has no address for its home datacenter."))?;
    let key = option
        .auth_key
        .ok_or_else(|| anyhow!("The session has no key for its home datacenter."))?;
    Ok(encode_string_session(&StringSession {
        dc_id: dc as u8,
        address: option.ipv4.ip().to_string(),
        port: option.ipv4.port(),
        auth_key: key.to_vec(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_a_gramjs_string() {
        let session = StringSession {
            dc_id: 5,
            address: "91.108.56.106".into(),
            port: 443,
            auth_key: vec![7u8; 256],
        };
        let text = encode_string_session(&session);
        assert_eq!(text.len(), 369);
        assert_eq!(decode_string_session(&text).unwrap(), session);
        let data = session_data(&text).unwrap();
        assert_eq!(data.home_dc, 5);
        assert_eq!(data.dc_options[&5].ipv4.to_string(), "91.108.56.106:443");
        assert_eq!(data.dc_options[&5].auth_key, Some([7u8; 256]));
    }

    #[test]
    fn reads_the_telethon_form() {
        let mut raw = vec![2u8, 149, 154, 167, 50];
        raw.extend_from_slice(&443i16.to_be_bytes());
        raw.extend_from_slice(&[1u8; 256]);
        let text = format!("1{}", STANDARD.encode(raw));
        assert_eq!(text.len(), 353);
        let parsed = decode_string_session(&text).unwrap();
        assert_eq!(parsed.address, "149.154.167.50");
        assert_eq!(parsed.port, 443);
    }

    #[test]
    fn logged_in_shapes() {
        let config: Config =
            serde_json::from_value(serde_json::json!({"sealed": "tls1.x"})).unwrap();
        assert!(assert_logged_in(&config).is_ok());
        let config: Config =
            serde_json::from_value(serde_json::json!({"apiId": 1, "apiHash": "h"})).unwrap();
        assert_eq!(
            assert_logged_in(&config).unwrap_err().to_string(),
            "Not logged in — run \"telstore login\" first."
        );
    }
}
