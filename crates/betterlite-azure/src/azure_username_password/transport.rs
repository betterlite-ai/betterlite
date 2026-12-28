use std::fmt;
use std::io;

use secrecy::{ExposeSecret as _, SecretSlice};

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

impl GrantReply {
    fn media(&self) -> Media {
        let Some(header) = self
            .content_type
            .as_deref()
            .filter(|value| !value.is_empty())
        else {
            return Media::Json;
        };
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

    pub(super) fn decode(&self, client_id: &str) -> Result<PasswordToken, UsernamePasswordError> {
        let media = self.media();
        let status = self.status;
        let body = self.body.expose_secret();
        let result = if media == Media::Unsupported && !body.is_empty() {
            Err(PasswordTokenError::UnsupportedMediaType)
        } else if status >= 500 {
            Err(PasswordTokenError::Http(status))
        } else {
            decode_password_token(body, client_id)
        };
        let source = match result {
            Ok(token) => return Ok(token),
            Err(error @ (PasswordTokenError::Record(_) | PasswordTokenError::Shared(_))) => {
                return Err(UsernamePasswordError::Token(error));
            }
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

pub trait Transport: Send + Sync {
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
