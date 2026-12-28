use std::fmt;
use std::io;
use std::time::Duration;

use chrono::{DateTime, NaiveDateTime};
use http::HeaderMap;
use num_traits::ToPrimitive as _;
use rs_charset::{ConvStatus, Converter, SCONV_FROM_CHARSET, canonical_name};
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

// Azure Identity ignores differences outside the error field when attaching a response.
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

// Like Message.get_param, take the first charset and leave its spelling intact.
fn charset(header: &str) -> &str {
    let mut quoted = false;
    let mut escaped = false;
    let parts = header.split(|ch| {
        if ch == '"' && !escaped {
            quoted = !quoted;
        }
        escaped = quoted && ch == '\\' && !escaped;
        ch == ';' && !quoted
    });
    parts
        .skip(1)
        .filter_map(|part| part.split_once('='))
        .find(|(key, _)| key.trim().eq_ignore_ascii_case("charset"))
        .map_or("utf-8", |(_, value)| value.trim().trim_matches('"'))
}

fn matching_json(header: &str, body: &str, msal: &str) -> Result<bool, PasswordTokenError> {
    let json = !body.is_empty() && json_media(header)?;
    let label = charset(header);
    let name = label.to_ascii_lowercase().replace([' ', '_'], "-");
    let codec = match name.as_str() {
        "utf-8" if label == "utf-8" => None,
        "u8" | "utf" | "cp65001" | "utf8-ucs2" | "utf8-ucs4" => Some("UTF-8"),
        "646" | "ansi-x3-4-1968" | "ansi-x3.4-1968" | "ansi-x3.4-1986" | "iso-646.irv-1991" => {
            Some("ASCII")
        }
        "u16" => Some("UTF-16"),
        "u32" => Some("UTF-32"),
        _ => canonical_name(&name).or_else(|| canonical_name(&name.replace('-', ""))),
    };
    let mut decoded = Vec::new();
    let core = match codec {
        None => msal,
        Some("UTF-8") => body,
        Some(source) => {
            let mut reader = Converter::new(source, "UTF-8", SCONV_FROM_CHARSET)
                .ok_or(PasswordTokenError::Charset)?;
            if reader.convert(body.as_bytes(), &mut decoded) != Ok(ConvStatus::Complete) {
                return Err(PasswordTokenError::Charset);
            }
            str::from_utf8(&decoded).map_err(PasswordTokenError::Utf8)?
        }
    };
    Ok(json && error_span(core)? == error_span(msal)?)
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
                let text = utf8.strip_prefix('\u{feff}').unwrap_or(utf8);
                let matched = matching_json(header, utf8, text)?;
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
    let allowed = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'.' | b'-');
    subtype == "json"
        || subtype
            .strip_suffix("+json")
            .is_some_and(|prefix| !prefix.is_empty() && prefix.bytes().all(allowed))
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
    let scale = seconds.as_ref().map_or(1_000_000_u64, |_| 1_000_000_000);
    let Some(value) = seconds
        .or_else(|| header("retry-after-ms"))
        .or_else(|| header("x-ms-retry-after-ms"))
    else {
        return Ok(Some(backoff));
    };
    let raw = value.trim();
    if raw.match_indices('_').any(|(index, _)| {
        let (left, right) = raw.split_at(index);
        !left.as_bytes().last().is_some_and(u8::is_ascii_digit)
            || !right.as_bytes().get(1).is_some_and(u8::is_ascii_digit)
    }) {
        return Err(io::Error::from(io::ErrorKind::InvalidData));
    }
    let delay = raw.replace('_', "").parse::<Decimal>().or_else(|_error| {
        DateTime::parse_from_rfc2822(raw)
            .map(|date| date.naive_utc())
            .or_else(|_| NaiveDateTime::parse_from_str(raw, "%A, %d-%b-%y %T GMT"))
            .or_else(|_| NaiveDateTime::parse_from_str(raw, "%a %b %e %T %Y"))
            .map(|date| Decimal::from(date.and_utc().timestamp().saturating_sub(now)))
            .map_err(|source| io::Error::new(io::ErrorKind::InvalidData, source))
    })?;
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
