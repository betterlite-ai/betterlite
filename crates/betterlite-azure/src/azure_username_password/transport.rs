use std::fmt;
use std::io;
use std::ops::Div as _;
use std::str::Utf8Error;
use std::time::Duration;

use http::HeaderMap;
use num_traits::ToPrimitive as _;
use regex::Regex;
use secrecy::{ExposeSecret as _, SecretSlice};
use serde::de::IgnoredAny;
use thiserror::Error;

use crate::azure_client_secret::transport::{Clock, HttpMethod, HttpReply};

use super::UsernamePasswordError as GrantError;
use super::token::{PasswordToken, PasswordTokenError as TokenError, decode_password_token};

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
    RetryAfter,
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

fn rejected(status: u16, media_type: Option<String>, source: ReplyError) -> GrantError {
    GrantError::Authentication {
        status,
        sdk_status: None,
        source: TokenError::RejectedReply { media_type, source },
    }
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
            .map_err(|error| rejected(status, self.content_type.clone(), error))?;
        let attached = (400..500).contains(&status);
        let result = if status >= 500 {
            Err(TokenError::Http(status))
        } else {
            decode_password_token(text.as_bytes(), client_id, now, attached)
        };
        result.map_err(|source| {
            if status == 200 && matches!(source, TokenError::Record(_) | TokenError::Shared(_)) {
                return GrantError::Token(source);
            }
            let sdk_status =
                (attached && matches!(source, TokenError::OAuth { .. })).then_some(status);
            GrantError::Authentication {
                status,
                sdk_status,
                source,
            }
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

pub(super) fn retry_seconds(
    header: &str,
    now: i64,
    parse_date: fn(&str) -> Option<i64>,
) -> Result<f64, ReplyError> {
    let raw = header.trim();
    let number = if raw.contains('_') && !Regex::new("(^|[^0-9])_|_([^0-9]|$)")?.is_match(raw) {
        raw.replace('_', "").parse::<f64>()
    } else {
        raw.parse()
    };
    if let Ok(delay) = number {
        return Ok(delay.max(0.0));
    }
    parse_date(raw)
        .and_then(|stamp| stamp.saturating_sub(now).max(0).to_f64())
        .ok_or(ReplyError::RetryAfter)
}

pub fn retry_delay(
    status: u16,
    headers: &HeaderMap,
    now: i64,
    backoff: Duration,
    parse_date: fn(&str) -> Option<i64>,
) -> Result<Option<Duration>, GrantError> {
    let header = |name| combined_header(headers, name).filter(|value| !value.is_empty());
    let seconds = header("retry-after");
    if status < 400
        || (seconds.is_none() && !matches!(status, 408 | 429 | 500 | 502..=504 | 506..=998))
    {
        return Ok(None);
    }
    let scale = seconds.as_ref().map_or(1000.0_f64, |_| 1.0);
    let Some(value) = seconds
        .or_else(|| header("retry-after-ms"))
        .or_else(|| header("x-ms-retry-after-ms"))
    else {
        return Ok(Some(backoff));
    };
    let delay = retry_seconds(&value, now, parse_date)
        .map_err(|error| rejected(status, combined_header(headers, "content-type"), error))?;
    let wait = delay.div(scale);
    let duration = Duration::try_from_secs_f64(wait).unwrap_or(Duration::MAX);
    Ok(Some(if wait > 0.0 { duration } else { backoff }))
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
