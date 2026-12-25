mod answer;
pub mod convert;
pub mod response;
mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::http::Uri;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::envelope::{allowed_response_headers, is_unsafe_header_name};
use betterlite_error::proxy_exception::ProxyException;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json as ModelJson;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
use betterlite_redact::structured::Payload;
use bytes::Bytes;

use crate::api::anthropic_messages_routes::errors::diagnostics::{
    MessagesDiagnostics as _, TracingDiagnostics,
};
use crate::api::proxy_diagnostics::BugReportNotices;
use crate::api::response_tail::header_input;
use crate::auth::auth_headers::lowercased_headers;
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::KeyHeaderView;
use crate::failure_hook::hook::FailureKey;
use crate::failure_hook::ports::FailureLogging;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::proxy_logging::state::route_hooks::post_call_failure_hook;
// ast-grep-ignore: no-long-names - ProxyLogging owns this hook name
use crate::proxy_logging::state::route_hooks::post_call_response_headers_hook as header_hook;
use crate::proxy_logging::state::{FailureCall as HookCall, ProxyLogging};
use crate::sse_error_frames::exception_detail_parts;

use self::answer::answer;

const CLIENT_DISCONNECT_STATUS: u16 = 499;
const CLIENT_DISCONNECT_DETAIL: &str = "Client disconnected the request";
const RETRY_AFTER: &str = "retry-after";

// The exception a route's except clause caught, in the four shapes _handle_llm_api_exception tells apart
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum LlmApiFailure {
    #[error("{}", .0.message)]
    Proxy(Box<ProxyException>),
    #[error("{status}: {detail}")]
    Http {
        status: u16,
        detail: JsonValue,
        headers: BTreeMap<String, String>,
    },
    #[error("the provider answered status {status}")]
    Upstream {
        status: u16,
        body: Bytes,
        headers: BTreeMap<String, String>,
    },
    #[error("{}", .0.message)]
    Other(Box<PlainFailure>),
}

// Any other exception: the attributes _handle_llm_api_exception reads off it with getattr
#[derive(Debug, Clone, PartialEq)]
pub struct PlainFailure {
    // None when the exception carries no status_code, which is what lets the bug report notice fire
    pub status: Option<u16>,
    pub message: String,
    pub error_type: Option<String>,
    pub param: Option<String>,
    pub openai_code: Option<String>,
    pub provider_specific_fields: BTreeMap<String, Payload>,
    pub headers: BTreeMap<String, String>,
    pub response_headers: BTreeMap<String, String>,
    pub timeout: Option<f64>,
    pub attribute_error: bool,
    pub cooldown_seconds: Option<f64>,
    // the exception a guardrail or another proxy hook raised, which the failure callbacks get back as it was raised
    pub hook: Option<Box<ProxyHookError>>,
}

// What the handler raises: a ProxyException, or the HTTPException an httpx.HTTPStatusError becomes
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LlmApiAnswer {
    Proxy(Box<ProxyException>),
    Status(StatusAnswer),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusAnswer {
    pub status: u16,
    pub detail: JsonValue,
    pub headers: BTreeMap<String, String>,
}

// The processor's state when the route failed: its key, its data, the call id and what the headers need
pub struct FailureCall<'call> {
    pub key: &'call UserAPIKeyAuth,
    pub data: JsonMap,
    pub call_id: Option<&'call str>,
    pub model_id: Option<&'call str>,
    pub version: Option<&'call str>,
    pub redactor: &'call Redactor,
    pub notices: &'call BugReportNotices,
    pub timing: DetailedTiming,
    // the request's own logging object, so the failure hook logs a proxy-only error on the request's state; None builds one
    pub logging: Option<Arc<dyn FailureLogging>>,
}

// _handle_llm_api_exception with _apply_router_cooldown_retry_after, for every route that runs base_process_llm_request
pub async fn handle_llm_api_exception(
    caught: LlmApiFailure,
    mut call: FailureCall<'_>,
    proxy_logging: &ProxyLogging,
) -> LlmApiAnswer {
    let disconnected = matches!(
        &caught,
        LlmApiFailure::Http { status: CLIENT_DISCONNECT_STATUS, detail: JsonValue::String(text), .. }
            if text == CLIENT_DISCONNECT_DETAIL
    );
    TracingDiagnostics.log_exception(call.call_id, &caught.to_string(), disconnected);
    // urlparse(str(proxy_server_request["url"])).path
    let path = call
        .data
        .get("proxy_server_request")
        .and_then(|request| request.get("url"))
        .and_then(JsonValue::as_str)
        .and_then(|url| url.parse::<Uri>().ok())
        .map(|uri| uri.path().to_owned());
    let target = HookTarget {
        data: &mut call.data,
        key: call.key,
        path: path.as_deref(),
        logging: call.logging.as_ref().map(Arc::clone),
    };
    let failure = replaced(caught, target, proxy_logging).await;
    let mut headers = failure_headers(&failure, &call);
    with_hook_headers(&mut headers, &call, proxy_logging).await;
    if let LlmApiFailure::Other(plain) = &failure
        && let Some(seconds) = plain.cooldown_seconds.filter(|seconds| *seconds > 0.0_f64)
    {
        headers.insert(RETRY_AFTER.to_owned(), seconds.ceil().to_string());
    }
    answer(failure, headers, &call, path.as_deref())
}

// post_call_response_headers_hook's headers over the custom headers, then every unsafe name dropped
async fn with_hook_headers(
    headers: &mut BTreeMap<String, String>,
    call: &FailureCall<'_>,
    proxy_logging: &ProxyLogging,
) {
    let snapshot = call
        .data
        .get("proxy_server_request")
        .and_then(|request| request.get("headers"))
        .and_then(|request_headers| {
            serde_json::from_value::<BTreeMap<String, String>>(request_headers.clone()).ok()
        });
    let callback = header_hook(
        proxy_logging,
        &call.data,
        call.key,
        &JsonValue::Null,
        snapshot.as_ref(),
    )
    .await;
    headers.extend(callback);
    headers.retain(|name, _| !is_unsafe_header_name(name));
}

// The request post_call_failure_hook runs over: its data, key, route path and logging object
pub(crate) struct HookTarget<'call> {
    pub(crate) data: &'call mut JsonMap,
    pub(crate) key: &'call UserAPIKeyAuth,
    pub(crate) path: Option<&'call str>,
    // None builds a fresh logging object for the hook
    pub(crate) logging: Option<Arc<dyn FailureLogging>>,
}

// post_call_failure_hook may hand back an HTTPException that replaces the caught exception
pub(crate) async fn replaced(
    failure: LlmApiFailure,
    target: HookTarget<'_>,
    proxy_logging: &ProxyLogging,
) -> LlmApiFailure {
    let raised = hook_error(&failure);
    let hook = HookCall {
        request_data: target.data,
        error: &raised,
        auth: target.key,
        key: FailureKey {
            request_route: target.path.map(str::to_owned),
            team_id: team_id(target.key).map(str::to_owned),
            logged_key_metadata: JsonMap::new(),
        },
        error_type: None,
        route: target.path,
        traceback: None,
        logging: target.logging,
    };
    match post_call_failure_hook(proxy_logging, hook).await {
        Some(replacement) => LlmApiFailure::Http {
            status: replacement.status,
            detail: JsonValue::String(replacement.detail),
            headers: BTreeMap::new(),
        },
        None => failure,
    }
}

// the exception the failure callbacks see; a hook's own exception stays as raised, so a guardrail block is still proxy-only, and any other plain failure with a status_code is a provider error
fn hook_error(failure: &LlmApiFailure) -> ProxyHookError {
    match failure {
        LlmApiFailure::Proxy(exception) => ProxyHookError::Proxy(exception.clone()),
        LlmApiFailure::Http { status, detail, .. } => ProxyHookError::Http {
            status: *status,
            detail: exception_detail_parts(detail).0,
        },
        LlmApiFailure::Other(plain) if let Some(raised) = &plain.hook => (**raised).clone(),
        LlmApiFailure::Other(plain) if let Some(status) = plain.status => {
            ProxyHookError::Provider {
                status,
                message: plain.message.clone(),
            }
        }
        LlmApiFailure::Upstream { .. } | LlmApiFailure::Other(_) => {
            ProxyHookError::Other(failure.to_string())
        }
    }
}

// getattr(e, "headers") or the provider's response headers through get_response_headers, with the custom headers over them
fn failure_headers(failure: &LlmApiFailure, call: &FailureCall<'_>) -> BTreeMap<String, String> {
    let empty = BTreeMap::new();
    let (own, received, timeout) = match failure {
        LlmApiFailure::Proxy(exception) => (&exception.headers, &empty, None),
        LlmApiFailure::Http { headers, .. } => (headers, &empty, None),
        LlmApiFailure::Upstream { headers, .. } => (&empty, headers, None),
        LlmApiFailure::Other(plain) => (&plain.headers, &plain.response_headers, plain.timeout),
    };
    let mut headers = allowed_response_headers(own, received);
    if let Ok(view) = KeyHeaderView::from_key(call.key) {
        let zero = Some(JsonValue::from(0_i64));
        let mut input = header_input(view, call.call_id, &JsonMap::new(), &call.data, zero);
        if let Some(id) = call.model_id {
            input.model_id = Some(id.to_owned());
        }
        input.version = call.version.map(str::to_owned);
        input.timeout = timeout;
        input.read_timing_from_logging = false;
        headers.extend(lowercased_headers(&custom_headers(&input, call.timing)));
    }
    headers
}

// maybe_get_model_id's logging object read: litellm_params at model_info, then at metadata.model_info
#[must_use]
pub fn logged_model_id(logging: &LoggingState) -> Option<String> {
    let params = &logging.litellm_params;
    if let Some(id) = info_id(params.get("model_info")) {
        return Some(id);
    }
    let Some(ModelJson::Object(metadata)) = params.get("metadata") else {
        return None;
    };
    info_id(metadata.get("model_info"))
}

fn info_id(info: Option<&ModelJson>) -> Option<String> {
    let Some(ModelJson::Object(fields)) = info else {
        return None;
    };
    let Some(ModelJson::Text(id)) = fields.get("id") else {
        return None;
    };
    (!id.is_empty()).then(|| id.clone())
}
