mod audio;
mod image;
pub(crate) mod logging;
pub(crate) mod moderation;
mod refusal;
mod rerank;
pub(crate) mod settlement;
pub(crate) mod tests;

use std::sync::{Arc, Mutex};

use axum::http::HeaderMap;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::passthrough_stream_logging::types::EndpointType;
use betterlite_openai::openai_base_config::Object as JsonMap;
use tokio_util::task::TaskTracker;

use crate::app::inference::failure_logging::{HookStep, hook_step};
use crate::app::inference::success_logging::write_back::{metadata_snapshot, write_back_edits};
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::proxy_logging::state::ProxyLogging;
// ast-grep-ignore: no-long-names - the name LiteLLM's route calls it by
use crate::proxy_logging::state::route_hooks::post_call_response_headers_hook as headers_hook;
use crate::proxy_logging::state::route_hooks::{
    post_call_success_hook, pre_call_hook, update_request_status,
};
use crate::routes::chat::call_hooks::{header_texts, overlay};
use crate::state::ServerState;

const HIDDEN_PARAMS: &str = "_hidden_params";
const ADDITIONAL_HEADERS: &str = "additional_headers";

// the ProxyLogging steps a LiteLLM handler calls itself when it never runs base_process_llm_request
pub(crate) struct HandlerHooks {
    pub(crate) logging: Arc<ProxyLogging>,
    // the server's tracker, where asyncio.create_task(update_request_status(...)) runs
    pub(crate) tasks: TaskTracker,
}

impl HandlerHooks {
    pub(crate) fn from_server(state: &ServerState) -> Arc<Self> {
        Arc::new(Self {
            logging: Arc::clone(&state.shared.proxy_logging),
            tasks: state.shared.http.tracker.clone(),
        })
    }

    // data = await pre_call_hook(...): a refusal leaves the data as it was, which the failure hook then sees
    pub(crate) async fn pre_call(
        &self,
        key: &UserAPIKeyAuth,
        data: &mut JsonMap,
        call_type: CallType,
    ) -> Result<(), ProxyHookError> {
        let sent = Some(data.clone());
        let call = HookCallType::Known(call_type);
        let hooked = pre_call_hook(&self.logging, key, sent, call, EndpointType::Generic).await?;
        if let Some(answered) = hooked {
            *data = answered;
        }
        Ok(())
    }

    // asyncio.create_task(update_request_status(...)): the write runs on the tracker and the route never waits on it
    pub(crate) fn succeeded(&self, call_id: &str) {
        let logging = Arc::clone(&self.logging);
        let id = call_id.to_owned();
        drop(self.tasks.spawn(async move {
            update_request_status(&logging, &id, RequestStatus::Success).await;
        }));
    }

    pub(crate) async fn post_success(
        &self,
        data: &mut JsonMap,
        key: &UserAPIKeyAuth,
        reply: (JsonValue, &mut JsonMap),
        logging: Option<&Mutex<LoggingState>>,
    ) -> Result<JsonValue, ProxyHookError> {
        let (body, hidden) = reply;
        let sent = with_hidden(body, hidden);
        let before = metadata_snapshot(data);
        let hooked = post_call_success_hook(&self.logging, data, key, sent).await;
        if let Some(state) = logging {
            write_back_edits(state, &before, data);
        }
        let mut answered = hooked?;
        let kept = answered
            .as_object_mut()
            .and_then(|map| map.remove(HIDDEN_PARAMS));
        // hidden_params.get("additional_headers", {}): hidden params without the key send no extra headers
        if let Some(JsonValue::Object(mut returned)) = kept {
            match returned.remove(ADDITIONAL_HEADERS) {
                Some(headers) => drop(hidden.insert(ADDITIONAL_HEADERS.to_owned(), headers)),
                None => drop(hidden.remove(ADDITIONAL_HEADERS)),
            }
        }
        Ok(answered)
    }

    // the hook reads dict(request.headers) and answers the headers the route lays over its own
    pub(crate) async fn response_headers(
        &self,
        data: &JsonMap,
        key: &UserAPIKeyAuth,
        response: &JsonValue,
        request_headers: &HeaderMap,
    ) -> HeaderMap {
        let received = header_texts(request_headers);
        let added = headers_hook(&self.logging, data, key, response, Some(&received)).await;
        let mut headers = HeaderMap::new();
        overlay(&mut headers, added);
        headers
    }

    // the handler built no logging object, so the hook builds one; LiteLLM's handlers drop what it answers and raise their own error
    pub(crate) async fn failed(
        &self,
        key: &UserAPIKeyAuth,
        data: &JsonMap,
        error: &ProxyHookError,
    ) {
        let step = HookStep {
            data,
            error,
            key,
            route: None,
        };
        let _replacement = Box::pin(hook_step(&self.logging, step, None)).await;
    }
}

// the typed response keeps _hidden_params for the hooks, and the client body never carries it
pub(crate) fn with_hidden(mut body: JsonValue, hidden: &JsonMap) -> JsonValue {
    if let JsonValue::Object(fields) = &mut body {
        fields.insert(HIDDEN_PARAMS.to_owned(), JsonValue::Object(hidden.clone()));
    }
    body
}

// Limiter callbacks and built-in hooks encode ProxyRateLimitError as two kinds of proxy 429, even without headers.
pub(crate) fn handler_error(mut error: ProxyHookError) -> ProxyHookError {
    if let ProxyHookError::Proxy(exception) = &mut error
        && exception.code == "429"
        && matches!(
            exception.error_type.as_str(),
            "rate_limit_error" | "throttling_error"
        )
    {
        exception.error_type = String::from("throttling_error");
        exception.headers.clear();
    }
    error
}
