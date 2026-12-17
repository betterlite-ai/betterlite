use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_http::proxy::limits::{
    HeadersTooLarge, ReadError, TransportLimits, check_headers, read_bounded,
};
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderValue, InvalidHeaderValue};
use reqwest::{Response, StatusCode};
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::PromptSecurity;
use crate::guardrail_base::failure::GuardrailFailure;
use crate::guardrail_message_scope::Object;
use crate::prompt_security_files::log::{log_api_request, log_api_response};
use crate::prompt_security_files::wire::Action;

#[derive(Debug, Error)]
pub(super) enum ProtectError {
    #[error("invalid Prompt Security request header")]
    Header(#[from] InvalidHeaderValue),
    #[error("Prompt Security request failed")]
    Request(#[from] reqwest::Error),
    #[error("Prompt Security returned {0}")]
    Status(StatusCode),
    #[error(transparent)]
    Headers(#[from] HeadersTooLarge),
    #[error(transparent)]
    Body(#[from] ReadError),
    #[error("invalid Prompt Security JSON response")]
    Decode(#[from] serde_json::Error),
}

impl From<ProtectError> for GuardrailFailure {
    fn from(error: ProtectError) -> Self {
        let detail = error.to_string();
        let status = match &error {
            ProtectError::Status(code) => code.as_u16(),
            ProtectError::Request(source) | ProtectError::Body(ReadError::Failed(source))
                if source.is_timeout() =>
            {
                StatusCode::REQUEST_TIMEOUT.as_u16()
            }
            ProtectError::Header(_)
            | ProtectError::Headers(_)
            | ProtectError::Request(_)
            | ProtectError::Body(_)
            | ProtectError::Decode(_) => return Self::Other(detail),
        };
        Self::Http { status, detail }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Content<'data> {
    Messages(&'data [GuardrailValue]),
    Response(&'data str),
}

#[derive(Serialize)]
struct Payload<'data> {
    #[serde(flatten)]
    content: Content<'data>,
    user: Option<&'data str>,
    system_prompt: Option<&'data str>,
}

#[derive(Default, Deserialize)]
pub(super) struct Verdict {
    pub(super) action: Option<Action>,
    pub(super) violations: Option<Vec<String>>,
    pub(super) modified_messages: Option<Vec<Object>>,
    pub(super) modified_text: Option<String>,
}

#[derive(Default, Deserialize)]
struct ResultSides {
    prompt: Option<Verdict>,
    response: Option<Verdict>,
}

#[derive(Deserialize)]
struct Reply {
    result: Option<ResultSides>,
}

pub(super) fn headers(key: &SecretString, alias: Option<&str>) -> Result<HeaderMap, ProtectError> {
    let mut result = HeaderMap::new();
    let mut app_id = HeaderValue::from_str(key.expose_secret())?;
    app_id.set_sensitive(true);
    result.insert("app-id", app_id);
    result.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if let Some(value) = alias.filter(|name| !name.is_empty()) {
        result.insert("x-litellm-key-alias", HeaderValue::from_str(value)?);
    }
    Ok(result)
}

pub(super) async fn post(
    guard: &PromptSecurity,
    content: Content<'_>,
    alias: Option<&str>,
) -> Result<Verdict, ProtectError> {
    let settings = &guard.files.settings;
    let url = format!("{}/api/protect", settings.api_base);
    let request_headers = headers(&settings.api_key, alias)?;
    let summary = match &content {
        Content::Messages(messages) => format!("messages_count={}", messages.len()),
        Content::Response(text) => format!("response_length={}", text.chars().count()),
    };
    log_api_request("POST", &url, &request_headers, &summary);
    let payload = Payload {
        content,
        user: alias.or(guard.user.as_deref()),
        system_prompt: guard.system_prompt.as_deref(),
    };
    let response = guard
        .files
        .client
        .post(&url)
        .headers(request_headers)
        .timeout(settings.request_timeout)
        .json(&payload)
        .send()
        .await?;
    decode(
        response,
        &url,
        &payload.content,
        settings.max_response_bytes,
    )
    .await
}

async fn decode(
    mut response: Response,
    url: &str,
    content: &Content<'_>,
    limit: usize,
) -> Result<Verdict, ProtectError> {
    let status = response.status();
    if !status.is_success() {
        return Err(ProtectError::Status(status));
    }
    check_headers(response.headers(), TransportLimits::DEFAULT.header_bytes)?;
    let bytes = read_bounded(&mut response, limit).await?;
    let reply: Reply = serde_json::from_slice(&bytes)?;
    let result = reply.result.unwrap_or_default();
    let verdict = match content {
        Content::Messages(_) => result.prompt,
        Content::Response(_) => result.response,
    }
    .unwrap_or_default();
    log_api_response(
        url,
        status.as_u16(),
        &format!("action={:?}", verdict.action),
    );
    Ok(verdict)
}
