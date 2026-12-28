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
use serde::de::IgnoredAny;

use crate::azure_client_secret::transport::{HttpMethod, HttpReply};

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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Media {
    Json,
    Text,
    Unsupported,
}

fn media_type(header: &str) -> Media {
    if header.is_empty() {
        return Media::Json;
    }
    let essence = header.split_once(';').map_or(header, |(kind, _)| kind);
    let lower = essence.trim().to_ascii_lowercase();
    // Azure Core retries the XML decoder as JSON, but leaves ordinary text undecoded.
    if lower.contains("xml") {
        return Media::Json;
    }
    match lower.split_once('/') {
        Some(("application" | "text", subtype)) if json_subtype(subtype) => Media::Json,
        Some(("text", _)) => Media::Text,
        Some(_) | None => Media::Unsupported,
    }
}

fn grant_body<'body>(
    media: Media,
    header: &str,
    body: &'body [u8],
) -> Result<&'body [u8], PasswordTokenError> {
    if media == Media::Unsupported && !body.is_empty() {
        return Err(PasswordTokenError::UnsupportedMediaType);
    }
    // Azure Core first decodes the declared charset. MSAL then reads the same bytes as UTF-8.
    if let Ok(mime) = header.trim().parse::<Mime>()
        && let Some(label) = mime.get_param(CHARSET)
        && let Some(encoding) = Encoding::for_label(label.as_str().as_bytes())
        && encoding != UTF_8
    {
        let (text, malformed) = encoding.decode_with_bom_removal(body);
        if malformed {
            return Err(PasswordTokenError::Charset);
        }
        if media == Media::Json {
            serde_json::from_str::<IgnoredAny>(&text).map_err(PasswordTokenError::Json)?;
        }
    }
    let utf8 = str::from_utf8(body).map_err(PasswordTokenError::Utf8)?;
    Ok(utf8.strip_prefix('\u{feff}').unwrap_or(utf8).as_bytes())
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
        let media = media_type(header);
        let result = grant_body(media, header, body).and_then(|bytes| {
            if status >= 500 {
                return Err(PasswordTokenError::Http(status));
            }
            decode_password_token(bytes, client_id, now, status >= 400 && media == Media::Json)
        });
        let source = match result {
            Ok(token) => return Ok(token),
            Err(error) => error,
        };
        // For text, Azure Identity stores a placeholder that only matches the literal oauth_error.
        let oauth = matches!(&source, PasswordTokenError::OAuth { code, .. }
        if media == Media::Json || code.as_deref() == Some("oauth_error"));
        let sdk_status = (status >= 400 && oauth).then_some(status);
        Err(UsernamePasswordError::Authentication {
            status,
            sdk_status,
            source,
        })
    }
}

fn json_subtype(subtype: &str) -> bool {
    match subtype.strip_suffix("+json") {
        Some(prefix) => {
            !prefix.is_empty()
                && prefix
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'.' | b'-'))
        }
        None => subtype == "json",
    }
}

pub const GRANT_BACKOFFS: [Duration; 3] = [
    Duration::ZERO,
    Duration::from_millis(1600),
    Duration::from_millis(3200),
];

#[must_use]
pub fn retry_delay(
    status: u16,
    headers: &HeaderMap,
    now: i64,
    backoff: Duration,
) -> Option<Duration> {
    let header = |name| headers.get(name).filter(|value| !value.is_empty());
    let seconds = header("retry-after");
    if status < 400
        || (seconds.is_none() && !matches!(status, 408 | 429 | 500 | 502..=504 | 506..=998))
    {
        return None;
    }
    let raw = seconds
        .or_else(|| header("retry-after-ms"))
        .or_else(|| header("x-ms-retry-after-ms"));
    let Some(value) = raw.and_then(|item| item.to_str().ok()) else {
        return Some(backoff);
    };
    let delay = if let Ok(number) = value.trim().parse::<Decimal>() {
        let scale = if seconds.is_some() {
            1_000_000_000_u64
        } else {
            1_000_000_u64
        };
        number
            .max(Decimal::ZERO)
            .checked_mul(Decimal::from(scale))
            .and_then(|nanos| nanos.to_u64())
            .map_or(Duration::MAX, Duration::from_nanos)
    } else {
        DateTime::parse_from_rfc2822(value.trim())
            .ok()
            .and_then(|date| u64::try_from(date.timestamp().saturating_sub(now)).ok())
            .map_or(Duration::ZERO, Duration::from_secs)
    };
    Some(if delay.is_zero() { backoff } else { delay })
}

pub trait Transport: Send + Sync {
    fn now_unix_seconds(&self) -> i64 {
        Utc::now().timestamp()
    }

    fn send(&self, request: &HttpRequest) -> io::Result<HttpReply>;

    fn send_grant(&self, request: &HttpRequest) -> io::Result<GrantReply> {
        let reply = self.send(request)?;
        Ok(GrantReply {
            status: reply.status,
            content_type: None,
            body: SecretSlice::from(reply.body.expose_secret().as_bytes().to_vec()),
        })
    }
}
