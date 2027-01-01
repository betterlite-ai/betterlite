use axum::http::HeaderMap;
use axum::http::request::Parts;
use betterlite_auth::auth_request_policy::bytes::check_response_size;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::response_id_traversal::response_id::ResponseRewriteError;
use betterlite_openai::openai_base_config::Object as JsonMap;
use serde::de::DeserializeOwned;

use crate::api::anthropic_messages_routes::restamp::override_model;
use crate::api::llm_api_exception::LlmApiFailure;
use crate::api::llm_api_exception::convert::Raised;
use crate::api::response_tail::{finish_body, header_cost, header_input};
use crate::auth::auth_headers::lowercased_headers;
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::{CustomHeadersError, KeyHeaderView, LoggingHeaderView};
use crate::proxy_logging::state::route_hooks::post_call_success_hook;
// ast-grep-ignore: no-long-names - ProxyLogging owns this hook name
use crate::proxy_logging::state::route_hooks::post_call_response_headers_hook as header_hook;
use crate::routes::chat::call_hooks::overlay;
use crate::server::ServerError;
use crate::state::ServerState;

const HIDDEN_PARAMS: &str = "_hidden_params";

// What a base_process_llm_request pipeline can fail on itself, which LiteLLM would raise as a plain exception with no status
#[derive(Debug, thiserror::Error)]
pub enum PipelineError {
    #[error("a JSON value the pipeline carries could not be converted: {0}")]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    KeyFields(#[from] CustomHeadersError),
    #[error("the logging object's header view could not be built: {0}")]
    LoggingView(#[from] ResponseRewriteError),
    #[error("the logging wiring could not start: {0}")]
    Wiring(#[source] Box<ServerError>),
}

impl From<PipelineError> for LlmApiFailure {
    fn from(error: PipelineError) -> Self {
        Self::from(Raised {
            status: None,
            message: error.to_string(),
        })
    }
}

// What the success tail reads off the processor besides self.data
pub struct TailCall<'call> {
    pub state: &'call ServerState,
    pub key: &'call UserAPIKeyAuth,
    pub request: &'call Parts,
    pub call_id: Option<&'call str>,
    pub version: &'call str,
}

// What the success tail reads of a call: its fields, the logging object's header view when the route holds the object, and whether its call type is unbilled
pub trait TailSource: Sync {
    fn tail(&self) -> &TailCall<'_>;
    fn logging(&self) -> Option<&LoggingHeaderView>;
    fn unbilled(&self) -> bool;

    // the model the client named before an alias rewrote it, restored on the body after the success hook
    fn client_model(&self) -> Option<&str> {
        None
    }
}

impl TailSource for TailCall<'_> {
    fn tail(&self) -> &TailCall<'_> {
        self
    }

    fn logging(&self) -> Option<&LoggingHeaderView> {
        None
    }

    fn unbilled(&self) -> bool {
        false
    }
}

// A call whose logging object reaches get_custom_headers, as the file routes pass it; an unbilled call's header cost is 0.0
pub struct LoggedTail<'call> {
    pub call: TailCall<'call>,
    pub logging: LoggingHeaderView,
    pub unbilled: bool,
}

impl TailSource for LoggedTail<'_> {
    fn tail(&self) -> &TailCall<'_> {
        &self.call
    }

    fn logging(&self) -> Option<&LoggingHeaderView> {
        Some(&self.logging)
    }

    fn unbilled(&self) -> bool {
        self.unbilled
    }
}

// The 200 answer: the custom headers with the headers hook's over them, and the finished body
pub struct JsonAnswer<Body> {
    pub headers: HeaderMap,
    pub body: Body,
}

// The JSON tail of _process_llm_request: the success hook over the response with its hidden params, then the custom headers from the hidden params it hands back
pub async fn finish_json<Body, Source>(
    call: &Source,
    data: &mut JsonMap,
    mut body: JsonMap,
    hidden: JsonMap,
) -> Result<JsonAnswer<Body>, LlmApiFailure>
where
    Body: DeserializeOwned,
    Source: TailSource,
{
    let tail = call.tail();
    body.insert(HIDDEN_PARAMS.to_owned(), JsonValue::Object(hidden.clone()));
    let mut answered = post_call_success_hook(
        &tail.state.shared.proxy_logging,
        data,
        tail.key,
        JsonValue::Object(body),
    )
    .await?;
    // getattr(response, "_hidden_params", {}) read again after the hook, over what the call returned
    let mut current = hidden;
    if let Some(JsonValue::Object(updated)) = answered.get(HIDDEN_PARAMS) {
        current.extend(updated.clone());
    }
    // is_unbilled_non_inference_call_from_params forces the call's own cost to 0.0 after the hook, and only the guardrail cost adds to it
    if call.unbilled() {
        current.insert("response_cost".to_owned(), JsonValue::from(0.0_f64));
    }
    let cost = header_cost(&current, data);
    let headers = success_headers(call, data, &current, cost)?;
    if let JsonValue::Object(fields) = &mut answered {
        override_model(fields, &current, data, call.client_model());
        finish_body(fields, data);
    }
    sized(tail, data, &answered, headers).await
}

// the headers hook over the finished body, then check_response_size_is_safe
async fn sized<Body>(
    call: &TailCall<'_>,
    data: &JsonMap,
    answered: &JsonValue,
    custom: HeaderMap,
) -> Result<JsonAnswer<Body>, LlmApiFailure>
where
    Body: DeserializeOwned,
{
    let headers = hooked_headers(call, data, answered, custom).await;
    let encoded = serde_json::to_vec(answered).map_err(PipelineError::from)?;
    let policy = &call.state.config.sections.auth_request_policy;
    check_response_size(&encoded, policy.max_response_size_mb)
        .map_err(|error| LlmApiFailure::Proxy(Box::new(error.into_proxy_exception())))?;
    let body = serde_json::from_slice(&encoded).map_err(PipelineError::from)?;
    Ok(JsonAnswer { headers, body })
}

// post_call_response_headers_hook over the response, with the headers it hands back over the custom ones
pub async fn hooked_headers(
    call: &TailCall<'_>,
    data: &JsonMap,
    response: &JsonValue,
    mut headers: HeaderMap,
) -> HeaderMap {
    let request_headers = lowercased_headers(&call.request.headers);
    let callback = header_hook(
        &call.state.shared.proxy_logging,
        data,
        call.key,
        response,
        Some(&request_headers),
    )
    .await;
    overlay(&mut headers, callback);
    headers
}

// get_custom_headers over the key, the call id, the hidden params and the version
pub fn success_headers<Source>(
    call: &Source,
    data: &JsonMap,
    hidden: &JsonMap,
    cost: Option<JsonValue>,
) -> Result<HeaderMap, LlmApiFailure>
where
    Source: TailSource,
{
    let tail = call.tail();
    let view = KeyHeaderView::from_key(tail.key).map_err(PipelineError::from)?;
    let mut input = header_input(view, tail.call_id, hidden, data, cost);
    input.version = Some(tail.version.to_owned());
    input.logging = call.logging().cloned();
    Ok(custom_headers(
        &input,
        tail.state.config.sections.detailed_timing,
    ))
}
