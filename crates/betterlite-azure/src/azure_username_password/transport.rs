use std::fmt;
use std::io;
use std::str::Utf8Error;
use std::time::Duration;

use chrono::DateTime;
use http::HeaderMap;
use num_traits::ToPrimitive as _;
use regex::Regex;
use rust_decimal::{Decimal, Error as DecimalError};
use secrecy::{ExposeSecret as _, SecretSlice};
use serde::de::IgnoredAny;
use thiserror::Error;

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

#[derive(Debug, Error)]
pub enum ReplyError {
    #[error("unsupported token response media type")]
    UnsupportedMediaType,
    #[error("invalid retry delay")]
    RetryAfter(#[source] Option<chrono::ParseError>),
    #[error("retry delay outside the decimal range")]
    RetryNumber(#[source] DecimalError),
    #[error("invalid grant header pattern")]
    Pattern(#[from] regex::Error),
    #[error("the token response is not UTF-8")]
    Utf8(#[source] Utf8Error),
    #[error("the token response is not JSON")]
    Json(#[from] serde_json::Error),
}

fn validate_media(header: &str) -> Result<(), ReplyError> {
    if header.is_empty() {
        return Ok(());
    }
    let essence = header.split_once(';').map_or(header, |(kind, _)| kind);
    let json = Regex::new(r"^(application|text)/([0-9a-z+.-]+\+)?json$")?;
    if !json.is_match(&essence.trim().to_ascii_lowercase()) {
        return Err(ReplyError::UnsupportedMediaType);
    }
    // Commas outside quoted parameters separate combined Content-Type values.
    let params =
        Regex::new(r#"(?i)"(?:\\.|[^"\\])*"|(?P<comma>,)|;\s*charset\s*=\s*(?P<charset>[^;,]*)"#)?;
    for part in params.captures_iter(header) {
        if part.name("comma").is_some() {
            return Err(ReplyError::UnsupportedMediaType);
        }
        if let Some(label) = part.name("charset") {
            let value = label.as_str().trim();
            if !value.eq_ignore_ascii_case("utf-8") && !value.eq_ignore_ascii_case("\"utf-8\"") {
                return Err(ReplyError::UnsupportedMediaType);
            }
        }
    }
    Ok(())
}

impl GrantReply {
    fn json_body(&self) -> Result<&str, ReplyError> {
        validate_media(self.content_type.as_deref().unwrap_or_default().trim())?;
        let utf8 = str::from_utf8(self.body.expose_secret()).map_err(ReplyError::Utf8)?;
        let text = utf8.strip_prefix('\u{feff}').unwrap_or(utf8);
        serde_json::from_str::<IgnoredAny>(text)?;
        Ok(text)
    }

    pub fn decode(&self, client_id: &str, now: i64) -> Result<PasswordToken, GrantError> {
        let status = self.status;
        let text = self
            .json_body()
            .map_err(|source| GrantError::Authentication {
                status,
                sdk_status: None,
                source: PasswordTokenError::RejectedReply {
                    media_type: self.content_type.clone(),
                    source,
                },
            })?;
        let attached = (400..500).contains(&status);
        let result = if status >= 500 {
            Err(PasswordTokenError::Http(status))
        } else {
            decode_password_token(text.as_bytes(), client_id, now, attached)
        };
        let source = match result {
            Ok(token) => return Ok(token),
            Err(error @ (PasswordTokenError::Record(_) | PasswordTokenError::Shared(_)))
                if status == 200 =>
            {
                return Err(GrantError::Token(error));
            }
            Err(error) => error,
        };
        let sdk_status =
            (attached && matches!(source, PasswordTokenError::OAuth { .. })).then_some(status);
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

fn retry_seconds(raw: &str, now: i64) -> Result<Decimal, ReplyError> {
    if raw
        .splitn(2, '.')
        .all(|part| !part.is_empty() && part.as_bytes().iter().all(u8::is_ascii_digit))
    {
        return raw.parse().map_err(ReplyError::RetryNumber);
    }
    let date =
        DateTime::parse_from_rfc2822(raw).map_err(|source| ReplyError::RetryAfter(Some(source)))?;
    // Chrono stores leap seconds as extra nanoseconds and accepts more date forms than IMF-fixdate.
    if date.timestamp_subsec_nanos() != 0 || date.format("%a, %d %b %Y %T GMT").to_string() != raw {
        return Err(ReplyError::RetryAfter(None));
    }
    Ok(Decimal::from(date.timestamp().saturating_sub(now)))
}

pub fn retry_delay(
    status: u16,
    headers: &HeaderMap,
    now: i64,
    backoff: Duration,
) -> Result<Option<Duration>, GrantError> {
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
    let delay = retry_seconds(value.trim(), now).map_err(|source| GrantError::Authentication {
        status,
        sdk_status: None,
        source: PasswordTokenError::RejectedReply {
            media_type: combined_header(headers, "content-type"),
            source,
        },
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

    fn send_grant(
        &self,
        request: &HttpRequest,
        _clock: &dyn Clock,
    ) -> Result<GrantReply, GrantError> {
        let reply = self.send(request)?;
        Ok(GrantReply {
            status: reply.status,
            content_type: None,
            body: SecretSlice::from(reply.body.expose_secret().as_bytes().to_vec()),
        })
    }
}
