use std::collections::BTreeMap;

use axum::http::HeaderMap;
use axum::http::StatusCode;
use betterlite_error::proxy_exception::{ProxyException, openai_error_type_for};
use betterlite_error::rate_limit::ProxyRateLimitError;
use betterlite_rate_limit::fail_closed::RateLimitUnverifiableError;
use betterlite_rate_limit::pre_call_hook::{PreCallHookError, PreCallHookRejection};
use betterlite_server_ops::hooks::rate_limit_pre_call::RateLimitPreCallError;

use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::sse_error_frames::exception_detail_parts;

#[derive(Debug, thiserror::Error)]
pub enum ConvertError {
    #[error("the request body could not be read as the rate-limit request data: {0}")]
    Read(#[source] serde_json::Error),
    #[error("the rate-limit request data could not be written back: {0}")]
    Write(#[source] serde_json::Error),
    #[error("the rate-limit request data is not a JSON object")]
    Shape,
}

// RateLimitPreCallError::into_response's status, detail and headers as a proxy exception
#[must_use]
pub fn gate_error(error: RateLimitPreCallError) -> ProxyHookError {
    match error {
        RateLimitPreCallError::MissingBatchLimiter { call_type } => {
            let message = format!("the batch rate limiter is not registered for {call_type:?}");
            proxy_error(503, message, BTreeMap::new())
        }
        RateLimitPreCallError::Hook(hook) => hook_error(&hook),
    }
}

fn hook_error(error: &PreCallHookError) -> ProxyHookError {
    match error.rejection() {
        Some(PreCallHookRejection::RateLimited(rate_limited)) => rate_limited_error(rate_limited),
        Some(PreCallHookRejection::Unverifiable(unverifiable)) => unverifiable_error(unverifiable),
        None => proxy_error(500, error.to_string(), BTreeMap::new()),
    }
}

// every limiter hook raises its ProxyRateLimitError as this 429 with the error's headers
pub(crate) fn rate_limited_error(rate_limited: &ProxyRateLimitError) -> ProxyHookError {
    let (message, fields) = exception_detail_parts(&rate_limited.detail);
    let headers = rate_limit_headers(rate_limited.headers.as_ref());
    let mut error = proxy_error(429, message, headers);
    if let (ProxyHookError::Proxy(exception), Some(detail)) = (&mut error, fields) {
        exception.provider_specific_fields = detail;
    }
    error
}

pub(crate) fn unverifiable_error(unverifiable: &RateLimitUnverifiableError) -> ProxyHookError {
    match StatusCode::from_u16(unverifiable.status_code) {
        Ok(_status) => {
            let message = unverifiable
                .detail
                .get("error")
                .cloned()
                .unwrap_or_else(|| unverifiable.to_string());
            proxy_error(unverifiable.status_code, message, BTreeMap::new())
        }
        Err(source) => {
            let message = format!(
                "the fail-closed rate-limit rejection carries status {} that HTTP cannot carry: {source}",
                unverifiable.status_code
            );
            proxy_error(500, message, BTreeMap::new())
        }
    }
}

fn rate_limit_headers(source: Option<&HeaderMap>) -> BTreeMap<String, String> {
    let Some(headers) = source else {
        return BTreeMap::new();
    };
    headers
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|text| (name.as_str().to_owned(), text.to_owned()))
        })
        .collect()
}

pub(crate) fn proxy_error(
    status: u16,
    message: String,
    headers: BTreeMap<String, String>,
) -> ProxyHookError {
    let code = status.to_string();
    let exception = ProxyException {
        message,
        error_type: openai_error_type_for(status).to_owned(),
        param: None,
        code: code.clone(),
        openai_code: Some(code),
        headers,
        provider_specific_fields: BTreeMap::new(),
    };
    ProxyHookError::from(exception)
}
