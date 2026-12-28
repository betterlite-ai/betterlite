use std::error::Error as StdError;
use std::io::ErrorKind::{InvalidData, InvalidInput, TimedOut, UnexpectedEof};
use std::iter::successors;
use std::str::Utf8Error;
use std::time::Duration;
use std::{fmt, io};

use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::transport_error::TransportError as Wire;
use betterlite_models::savings_evidence::numeric::round_decimal_lexeme as parse;
use http::HeaderMap;
use regex::Regex;
use rust_decimal::{Decimal, prelude::ToPrimitive as _};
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
    pub retry_after: Option<String>,
    pub content_type: Option<String>,
    pub body: SecretSlice<u8>,
}

#[derive(Debug, Error)]
pub enum ReplyError {
    #[error("unsupported token response media type")]
    UnsupportedMediaType,
    #[error("the token response contains no JSON grant")]
    NonJson,
    #[error("invalid retry delay")]
    RetryAfter,
    #[error("invalid grant header pattern")]
    Pattern(#[from] regex::Error),
    #[error("the token response is not UTF-8")]
    Utf8(#[source] Utf8Error),
    #[error("the token response is not JSON")]
    Json(#[from] serde_json::Error),
}

impl GrantReply {
    // MSAL caches terminal replies for integer seconds even though Azure Core accepts fractional waits.
    pub fn throttle_seconds(&self) -> Result<i64, GrantError> {
        let Some(header) = &self.retry_after else {
            let throttle = matches!(self.status, 400 | 429 | 500..);
            return Ok(if throttle { 60 } else { 0 });
        };
        let integer = Regex::new("^[+-]?[0-9](_?[0-9])*$")
            .map_err(ReplyError::Pattern)
            .map_err(|error| GrantError::rejected(self.status, self.content_type.clone(), error))?;
        let raw = header.trim();
        if !integer.is_match(raw) {
            return Ok(60);
        }
        let limit = if raw.starts_with('-') { 0 } else { 3600 };
        let seconds = raw.replace('_', "").parse::<i64>().unwrap_or(limit);
        Ok(seconds.clamp(0, 3600))
    }

    fn json_body(&self) -> Result<&str, ReplyError> {
        let header = self.content_type.as_deref().unwrap_or_default();
        let lower = header.trim().to_ascii_lowercase();
        let json = Regex::new(r"(?-u)^(application|text)/([0-9a-z+.-]+\+)?json\s*(;|$)")?;
        // Commas outside quoted parameters separate combined Content-Type values.
        let params = Regex::new(r#""(?:\\.|[^"\\])*"|(,)|;\s*charset\s*=\s*(?P<charset>[^;,]*)"#)?;
        for part in params.captures_iter(&lower) {
            let label = part.name("charset").map(|value| value.as_str().trim());
            if part.get(1).is_some() || !matches!(label, None | Some("utf-8" | "\"utf-8\"")) {
                return Err(ReplyError::UnsupportedMediaType);
            }
        }
        let utf8 = str::from_utf8(self.body.expose_secret()).map_err(ReplyError::Utf8)?;
        let text = utf8.strip_prefix('\u{feff}').unwrap_or(utf8);
        let is_json = lower.is_empty() || json.is_match(&lower);
        if text.is_empty() || (!is_json && lower.starts_with("text/")) {
            return Err(ReplyError::NonJson);
        }
        if !is_json {
            return Err(ReplyError::UnsupportedMediaType);
        }
        serde_json::from_str::<IgnoredAny>(text)?;
        Ok(text)
    }

    pub fn decode(&self, client_id: &str, now: i64) -> Result<PasswordToken, GrantError> {
        let status = self.status;
        let text = self
            .json_body()
            .map_err(|error| GrantError::rejected(status, self.content_type.clone(), error))?;
        let attached = (400..500).contains(&status);
        let result = if status >= 500 {
            Err(TokenError::Http(status))
        } else {
            decode_password_token(text.as_bytes(), client_id, now, attached)
        };
        result.map_err(|source| {
            if matches!(source, TokenError::Record(_) | TokenError::Shared(_)) {
                return GrantError::Token(status, source);
            }
            let oauth = matches!(source, TokenError::OAuth { .. });
            GrantError::Authentication {
                status,
                sdk_status: (attached && oauth).then_some(status),
                source,
            }
        })
    }
}

pub const GRANT_BACKOFF_MS: [u64; 9] = [
    0, 1600, 3200, 6400, 12_800, 25_600, 51_200, 102_400, 120_000,
];

fn combined_header(headers: &HeaderMap, name: &str) -> Option<String> {
    let mut parts = Vec::<String>::new();
    for value in headers.get_all(name) {
        parts.push(value.as_bytes().iter().copied().map(char::from).collect());
    }
    (!parts.is_empty()).then(|| parts.join(", "))
}

fn delay(raw: &str, shift: i32, date: &dyn Fn() -> Option<Decimal>) -> Result<Decimal, ReplyError> {
    let run = "[0-9](_?[0-9])*";
    let rule = format!(r"(?i-u)^[+-]?(inf(inity)?|nan|({run}\.?|({run})?\.{run})(e[+-]?{run})?)$");
    if !Regex::new(&rule)?.is_match(raw) {
        return date().ok_or(ReplyError::RetryAfter);
    }
    let number = raw.replace('_', "").to_ascii_lowercase();
    let (base, power) = number.split_once('e').unwrap_or((&number, "0"));
    let limit = power.strip_prefix('-').map_or(i32::MAX, |_| i32::MIN);
    let exponent = power.parse::<i32>().unwrap_or(limit);
    let shifted = format!("{base}e{}", exponent.saturating_add(shift));
    // At 10^324 scale the SDK rounds seconds once, but milliseconds round again after division by 1000.
    let half = Decimal::from_i128_with_scale(24_703_282_292_062_327_208_828_439_643, 28);
    let midpoint = half.saturating_mul(Decimal::new(if shift == 321 { 1001 } else { 1000 }, 3));
    let minimum = Decimal::new(1, 28);
    Ok(match base.trim_matches(['+', '0', '.']) {
        value if value.starts_with('-') || matches!(value, "" | "nan") => Decimal::ZERO,
        _ if parse(&shifted).is_ok_and(|value| value <= midpoint) => Decimal::ZERO,
        _ => parse(&number).unwrap_or(Decimal::MAX).max(minimum),
    })
}

pub fn retry_delay(
    status: u16,
    headers: &HeaderMap,
    now: Duration,
    backoff: Duration,
    date: fn(&str) -> Option<i64>,
) -> Result<Option<Duration>, GrantError> {
    let header = |name| combined_header(headers, name).filter(|value| !value.is_empty());
    let seconds = header("retry-after");
    let retryable = matches!(status, 408 | 429 | 500 | 502..=504 | 506..=998);
    if status < 400 || (seconds.is_none() && !retryable) {
        return Ok(None);
    }
    let (places, shift) = seconds.as_ref().map_or((3, 321_i32), |_| (0, 324_i32));
    let aliases = ["retry-after-ms", "x-ms-retry-after-ms"];
    let Some(value) = seconds.or_else(|| aliases.into_iter().find_map(header)) else {
        return Ok(Some(backoff));
    };
    let raw = value.trim();
    let amount = delay(raw, shift, &|| {
        let difference = Decimal::from(date(raw)?).saturating_sub(Decimal::from(now.as_secs()));
        Some(difference.saturating_sub(Decimal::new(i64::from(now.subsec_nanos()), 9)))
    })
    .map_err(|err| GrantError::rejected(status, combined_header(headers, "content-type"), err))?;
    let mut wait = amount.saturating_mul(Decimal::new(1, places));
    wait.rescale(9);
    let nanos = wait.fract().mantissa().to_u32().unwrap_or_default();
    Ok(Some(match wait.to_u64() {
        _ if amount <= Decimal::ZERO => backoff,
        Some(secs) => Duration::new(secs, nanos),
        None => Duration::MAX,
    }))
}

fn incomplete_read(error: &io::Error) -> bool {
    let Some(Wire::Body(body)) = error.get_ref().and_then(|err| err.downcast_ref::<Wire>()) else {
        return false;
    };
    // Inside reqwest's timeout layers, hyper wraps framing errors but codecs return I/O errors directly.
    let layers = successors(Some(body), |&err| err.source()?.downcast_ref());
    let transport = layers.last().and_then(StdError::source);
    let framing = transport.and_then(|err| err.source()?.downcast_ref());
    match framing.map(io::Error::kind) {
        Some(UnexpectedEof) => tracing::warn!("Incomplete download."),
        Some(InvalidInput | InvalidData) => tracing::warn!("Unable to stream download."),
        _ => return false,
    }
    true
}

pub fn retry_post(
    clock: &dyn Clock,
    date: fn(&str) -> Option<i64>,
    timeout: Duration,
    send: &mut dyn FnMut(Duration) -> io::Result<UpstreamResponse>,
    sleep: &dyn Fn(Duration),
) -> Result<GrantReply, GrantError> {
    let start = clock.monotonic();
    let remaining = || timeout.saturating_sub(clock.monotonic().duration_since(start));
    let expired = || GrantError::from(io::Error::from(TimedOut));
    let [mut statuses, mut connections, mut reads] = [0_u8..3, 0..3, 0..3];
    let mut backoff = GRANT_BACKOFF_MS.into_iter().map(Duration::from_millis);
    let mut base = Duration::ZERO;
    loop {
        let left = remaining();
        let response = send((!left.is_zero()).then_some(left).ok_or_else(expired)?);
        let truncated = response.as_ref().is_err_and(incomplete_read);
        if !truncated {
            base = backoff.next().unwrap_or_default();
        }
        let delay = match response {
            Ok(reply) if statuses.next().is_none() => return Ok(GrantReply::from(reply)),
            Ok(reply) => {
                let now = clock.now_unix();
                let Some(wait) = retry_delay(reply.status, &reply.headers, now, base, date)? else {
                    return Ok(GrantReply::from(reply));
                };
                wait
            }
            Err(error) => {
                let cause = error.get_ref().and_then(|err| err.downcast_ref::<Wire>());
                let budget = match cause {
                    Some(Wire::Connect(_) | Wire::ConnectTimeout(_)) => &mut connections,
                    Some(Wire::Body(_)) if truncated => &mut statuses,
                    Some(Wire::Deadline(_) | Wire::Request(_) | Wire::Body(_)) => &mut reads,
                    Some(_) | None => return Err(GrantError::from(error)),
                };
                budget.next().ok_or(error)?;
                base
            }
        };
        if delay >= remaining() {
            return Err(expired());
        }
        sleep(delay);
    }
}

impl From<UpstreamResponse> for GrantReply {
    fn from(reply: UpstreamResponse) -> Self {
        Self {
            status: reply.status,
            retry_after: combined_header(&reply.headers, "retry-after"),
            content_type: combined_header(&reply.headers, "content-type"),
            body: SecretSlice::from(reply.body),
        }
    }
}

pub trait Transport: Send + Sync {
    fn send(&self, request: &HttpRequest) -> io::Result<HttpReply>;

    fn send_grant(&self, post: &HttpRequest, _clock: &dyn Clock) -> Result<GrantReply, GrantError> {
        let reply = self.send(post)?;
        Ok(GrantReply::from(UpstreamResponse {
            status: reply.status,
            headers: HeaderMap::new(),
            body: reply.body.expose_secret().as_bytes().to_vec(),
        }))
    }
}
