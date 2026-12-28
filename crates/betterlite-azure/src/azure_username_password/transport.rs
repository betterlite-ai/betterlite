use std::fmt;
use std::io;
use std::time::Duration;

use chrono::{DateTime, NaiveDateTime};
use http::HeaderMap;
use num_traits::ToPrimitive as _;
use regex::Regex;
use rs_charset::{ConvStatus, Converter, SCONV_FROM_CHARSET, canonical_name};
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretSlice};
use serde::Deserialize;
use serde_json::value::RawValue;

use crate::azure_client_secret::transport::{Clock, HttpMethod, HttpReply};

use super::UsernamePasswordError as GrantError;
use super::token::{PasswordToken, PasswordTokenError, decode_password_token};

#[derive(Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: HttpMethod,
    pub url: String,
    pub query: Vec<(String, String)>,
    pub headers: Vec<(String, String)>,
    pub form: Vec<(String, String)>,
}

// the password travels in the form body, and a Debug of the request must not put it in a log line
impl fmt::Debug for HttpRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let form: Vec<(&str, &str)> = self
            .form
            .iter()
            .map(|(name, value)| match name.as_str() {
                "password" => (name.as_str(), "[redacted]"),
                _ => (name.as_str(), value.as_str()),
            })
            .collect();
        f.debug_struct("HttpRequest")
            .field("method", &self.method)
            .field("url", &self.url)
            .field("query", &self.query)
            .field("headers", &self.headers)
            .field("form", &form)
            .finish()
    }
}

#[derive(Debug)]
pub struct GrantReply {
    pub status: u16,
    pub content_type: Option<String>,
    pub body: SecretSlice<u8>,
}

#[derive(Deserialize)]
struct StoredError<'body> {
    #[serde(borrow)]
    error: Option<&'body RawValue>,
}

fn same_oauth_error(core: &str, msal: &str) -> Result<bool, PasswordTokenError> {
    let stored: StoredError<'_> = serde_json::from_str(core)?;
    let received: StoredError<'_> = serde_json::from_str(msal)?;
    Ok(stored.error.map(RawValue::get) == received.error.map(RawValue::get))
}

fn charset(header: &str, json: bool) -> Result<Option<&'static str>, PasswordTokenError> {
    // Skip quoted parameters and retain the first charset's original spelling.
    let params = Regex::new(r#"(?i)"(?:\\.|[^"\\])*"|;\s*charset\s*=\s*"?([^";]*)"#)?;
    let label = params
        .captures_iter(header)
        .find_map(|captures| captures.get(1))
        .map_or("utf-8", |value| value.as_str().trim());
    let name = label.to_ascii_lowercase().replace([' ', '_'], "-");
    // EBCDIC and UTF-8 cannot agree on JSON delimiters.
    let ebcdic = Regex::new(concat!(
        "^(?:(?:cp|csibm|ibm)?(?:037|424|500|1026)|(?:cp|ibm)?1140|cp875|ibm039|",
        "(?:cp|csibm|ibm)01140|ebcdic-(?:cp-(?:ca|nl|us|wt|he|be|ch)|us-37-euro))$"
    ))?;
    if json && ebcdic.is_match(&name) {
        return Err(PasswordTokenError::Charset);
    }
    Ok(match name.as_str() {
        "utf-8" if label == "utf-8" => None,
        "u8" | "utf" | "cp65001" | "utf8-ucs2" | "utf8-ucs4" => Some("UTF-8"),
        "646" | "ansi-x3-4-1968" | "ansi-x3.4-1968" | "ansi-x3.4-1986" | "iso-646.irv-1991" => {
            Some("ASCII")
        }
        "u16" => Some("UTF-16"),
        "u32" => Some("UTF-32"),
        "utf-16-le" | "unicodelittleunmarked" => Some("UTF-16LE"),
        "utf-16-be" | "unicodebigunmarked" => Some("UTF-16BE"),
        "utf16le" | "utf16be" | "utf32le" | "utf32be" => None,
        "utf-32-le" | "utf-32-be" => canonical_name(&name.replace('-', "")),
        "latin" | "latin-1" | "8859" | "iso8859" => Some("ISO-8859-1"),
        _ => canonical_name(&name).or_else(|| canonical_name(&format!("cp{name}"))),
    })
}

impl GrantReply {
    fn matching_json(&self, body: &str, msal: &str) -> Result<bool, PasswordTokenError> {
        let header = self.content_type.as_deref().unwrap_or_default();
        if body.is_empty() {
            return Ok(false);
        }
        let essence = header.split_once(';').map_or(header, |(kind, _)| kind);
        let kind = essence.trim().to_ascii_lowercase();
        let json = header.is_empty()
            || kind.contains("xml")
            || Regex::new(r"^(application|text)/([0-9a-z+.-]+\+)?json$")?.is_match(&kind);
        if !json && !kind.starts_with("text/") {
            return Err(PasswordTokenError::UnsupportedMediaType);
        }
        let mut decoded = Vec::new();
        let core = match charset(header, json)? {
            None => msal,
            Some("UTF-8") => body,
            Some(source) => {
                let mut reader = Converter::new(source, "UTF-8", SCONV_FROM_CHARSET)
                    .ok_or(PasswordTokenError::Charset)?;
                if (source.starts_with("UTF-16") && !body.len().is_multiple_of(2))
                    || reader.convert(body.as_bytes(), &mut decoded)? == ConvStatus::Replaced
                {
                    return Err(PasswordTokenError::Charset);
                }
                str::from_utf8(&decoded).map_err(PasswordTokenError::Utf8)?
            }
        };
        if json && !header.is_empty() {
            serde_json::from_str::<&RawValue>(core)?;
        }
        Ok(json
            && (400..500).contains(&self.status)
            && (core == msal || same_oauth_error(core, msal)?))
    }

    pub fn decode(&self, client_id: &str, now: i64) -> Result<PasswordToken, GrantError> {
        let body = self.body.expose_secret();
        let status = self.status;
        let mut attached = false;
        let result = str::from_utf8(body)
            .map_err(PasswordTokenError::Utf8)
            .and_then(|utf8| {
                let text = utf8.strip_prefix('\u{feff}').unwrap_or(utf8);
                attached = self.matching_json(utf8, text)?;
                if status >= 500 {
                    return Err(PasswordTokenError::Http(status));
                }
                decode_password_token(text.as_bytes(), client_id, now, attached)
            });
        let source = match result {
            Ok(token) => return Ok(token),
            Err(error @ (PasswordTokenError::Record(_) | PasswordTokenError::Shared(_)))
                if status == 200 =>
            {
                return Err(GrantError::Token(error));
            }
            Err(error) => error,
        };
        // For text, Azure Identity stores a placeholder that only matches the literal oauth_error.
        let oauth = matches!(&source, PasswordTokenError::OAuth { code, .. }
        if attached || code.as_deref() == Some("oauth_error"));
        let sdk_status = (status >= 400 && oauth).then_some(status);
        Err(GrantError::Authentication {
            status,
            sdk_status,
            source,
        })
    }
}

pub const GRANT_BACKOFF_MS: [u64; 3] = [0, 1600, 3200];

#[must_use]
pub fn combined_header(headers: &HeaderMap, name: &str) -> Option<String> {
    let values: Vec<String> = headers
        .get_all(name)
        .iter()
        .map(|value| value.as_bytes().iter().copied().map(char::from).collect())
        .collect();
    (!values.is_empty()).then(|| values.join(", "))
}

fn retry_seconds(raw: &str, now: i64) -> io::Result<Decimal> {
    let digits = "[0-9](?:_?[0-9])*";
    let numeric = Regex::new(&format!(
        r"^[+-]?(?:{digits}(?:\.(?:{digits})?)?|\.{digits})(?:[eE][+-]?{digits})?$"
    ))
    .map_err(io::Error::other)?;
    if numeric.is_match(raw) {
        return raw
            .replace('_', "")
            .parse::<Decimal>()
            .map_err(|source| io::Error::new(io::ErrorKind::InvalidData, source));
    }
    let date = DateTime::parse_from_rfc2822(raw)
        .or_else(|_| DateTime::parse_from_str(raw, "%A, %d-%b-%y %T %z"))
        .map(|date| date.naive_utc())
        .or_else(|_| NaiveDateTime::parse_from_str(raw, "%A, %d-%b-%y %T GMT"))
        .or_else(|_| NaiveDateTime::parse_from_str(raw, "%a %b %e %T %Y"))
        .map_err(|source| io::Error::new(io::ErrorKind::InvalidData, source))?
        .and_utc();
    if date.timestamp_subsec_nanos() != 0 {
        return Err(io::Error::from(io::ErrorKind::InvalidData));
    }
    Ok(Decimal::from(date.timestamp().saturating_sub(now)))
}

pub fn retry_delay(
    status: u16,
    headers: &HeaderMap,
    now: i64,
    backoff: Duration,
) -> io::Result<Option<Duration>> {
    let header = |name| combined_header(headers, name).filter(|value| !value.is_empty());
    let seconds = header("retry-after");
    if status < 400
        || (seconds.is_none() && !matches!(status, 408 | 429 | 500 | 502..=504 | 506..=998))
    {
        return Ok(None);
    }
    let scale = seconds.as_ref().map_or(1_000_000_u64, |_| 1_000_000_000);
    let Some(value) = seconds
        .or_else(|| header("retry-after-ms"))
        .or_else(|| header("x-ms-retry-after-ms"))
    else {
        return Ok(Some(backoff));
    };
    let delay = retry_seconds(value.trim(), now)?;
    let wait = delay
        .max(Decimal::ZERO)
        .checked_mul(Decimal::from(scale))
        .and_then(|nanos| nanos.to_u64())
        .map_or(Duration::MAX, Duration::from_nanos);
    Ok(Some(if wait.is_zero() { backoff } else { wait }))
}

pub trait Transport: Send + Sync {
    fn send(&self, request: &HttpRequest) -> io::Result<HttpReply>;

    fn send_grant(&self, request: &HttpRequest, _clock: &dyn Clock) -> io::Result<GrantReply> {
        let reply = self.send(request)?;
        Ok(GrantReply {
            status: reply.status,
            content_type: None,
            body: SecretSlice::from(reply.body.expose_secret().as_bytes().to_vec()),
        })
    }
}
