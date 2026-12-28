use std::fmt;
use std::io;
use std::time::Duration;

use chrono::{DateTime, Utc};
use encoding_rs::{Encoding, UTF_8};
use http::HeaderMap;
use mime::{CHARSET, Mime};
use num_traits::ToPrimitive as _;
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretSlice};
use serde::Deserialize;
use serde_json::value::RawValue;

use crate::azure_client_secret::transport::{Clock, HttpMethod, HttpReply};

use super::UsernamePasswordError;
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

fn json_media(header: &str) -> Result<bool, PasswordTokenError> {
    let essence = header.split_once(';').map_or(header, |(kind, _)| kind);
    let lower = essence.trim().to_ascii_lowercase();
    // Azure Core defaults to JSON and retries the XML decoder as JSON.
    if header.is_empty() || lower.contains("xml") {
        return Ok(true);
    }
    match lower.split_once('/') {
        Some(("application" | "text", subtype)) if json_subtype(subtype) => Ok(true),
        Some(("text", _)) => Ok(false),
        Some(_) | None => Err(PasswordTokenError::UnsupportedMediaType),
    }
}

// Both passes read the same JSON bytes. Compare only the error field, including nested
// strings Azure Identity uses for equality but never returns as part of the service code.
#[derive(Deserialize)]
struct StoredError<'body> {
    #[serde(borrow)]
    error: Option<&'body RawValue>,
}

fn error_span(text: &str) -> Result<Option<&str>, PasswordTokenError> {
    serde_json::from_str::<StoredError<'_>>(text)
        .map(|stored| stored.error.map(RawValue::get))
        .map_err(PasswordTokenError::Json)
}

fn matching_json(header: &str, body: &str) -> Result<bool, PasswordTokenError> {
    let json = !body.is_empty() && json_media(header)?;
    let mime = header.trim().parse::<Mime>().ok();
    let Some(label) = mime.as_ref().and_then(|kind| kind.get_param(CHARSET)) else {
        return Ok(json);
    };
    // A UTF-32 JSON delimiter always contains NUL bytes, incompatible with MSAL's UTF-8 pass.
    let name = label.as_str().to_ascii_lowercase().replace(['-', '_'], "");
    if matches!(name.as_str(), "utf32" | "utf32le" | "utf32be")
        || (matches!(name.as_str(), "ascii" | "usascii") && !body.is_ascii())
    {
        return Err(PasswordTokenError::Charset);
    }
    let encoding = Encoding::for_label(label.as_str().as_bytes()).unwrap_or(UTF_8);
    let (text, malformed) = encoding.decode_without_bom_handling(body.as_bytes());
    if malformed {
        return Err(PasswordTokenError::Charset);
    }
    Ok(json && (text == body || error_span(&text)? == error_span(body)?))
}

impl GrantReply {
    pub fn decode(
        &self,
        client_id: &str,
        now: i64,
    ) -> Result<PasswordToken, UsernamePasswordError> {
        let header = self.content_type.as_deref().unwrap_or_default();
        let body = self.body.expose_secret();
        let status = self.status;
        let mut attached = false;
        let result = str::from_utf8(body)
            .map_err(PasswordTokenError::Utf8)
            .and_then(|utf8| {
                let matched = matching_json(header, utf8)?;
                let text = utf8.strip_prefix('\u{feff}').unwrap_or(utf8);
                if status >= 500 {
                    return Err(PasswordTokenError::Http(status));
                }
                attached = status >= 400 && matched;
                decode_password_token(text.as_bytes(), client_id, now, attached)
            });
        let source = match result {
            Ok(token) => return Ok(token),
            Err(error @ (PasswordTokenError::Record(_) | PasswordTokenError::Shared(_)))
                if status == 200 =>
            {
                return Err(UsernamePasswordError::Token(error));
            }
            Err(error) => error,
        };
        // For text, Azure Identity stores a placeholder that only matches the literal oauth_error.
        let oauth = matches!(&source, PasswordTokenError::OAuth { code, .. }
        if attached || code.as_deref() == Some("oauth_error"));
        let sdk_status = (status >= 400 && oauth).then_some(status);
        Err(UsernamePasswordError::Authentication {
            status,
            sdk_status,
            source,
        })
    }
}

fn json_subtype(subtype: &str) -> bool {
    subtype == "json"
        || subtype.strip_suffix("+json").is_some_and(|prefix| {
            !prefix.is_empty()
                && prefix
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'.' | b'-'))
        })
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
    let scale = if seconds.is_some() {
        1_000_000_000_u64
    } else {
        1_000_000_u64
    };
    let Some(value) = seconds
        .or_else(|| header("retry-after-ms"))
        .or_else(|| header("x-ms-retry-after-ms"))
    else {
        return Ok(Some(backoff));
    };
    let delay = value.trim().parse::<Decimal>().or_else(|_error| {
        DateTime::parse_from_rfc2822(value.trim())
            .map(|date| Decimal::from(date.timestamp().saturating_sub(now)))
            .map_err(|source| io::Error::new(io::ErrorKind::InvalidData, source))
    })?;
    let wait = delay
        .max(Decimal::ZERO)
        .checked_mul(Decimal::from(scale))
        .and_then(|nanos| nanos.to_u64())
        .map_or(Duration::MAX, Duration::from_nanos);
    Ok(Some(if wait.is_zero() { backoff } else { wait }))
}

struct SystemClock;

impl Clock for SystemClock {
    fn now_unix_seconds(&self) -> i64 {
        Utc::now().timestamp()
    }
}

pub trait Transport: Send + Sync {
    fn clock(&self) -> &dyn Clock {
        &SystemClock
    }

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
