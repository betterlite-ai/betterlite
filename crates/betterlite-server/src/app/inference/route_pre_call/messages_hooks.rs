use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use async_trait::async_trait;
use axum::http::HeaderMap;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::guardrails::streaming_rewrite::shapes::RequestData;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;
use tokio_util::task::TaskTracker;

use crate::api::anthropic_messages_routes::hooks::{
    DuringCall, FailedCall, FailureException, HookError, MessagesHooks, SuccessfulCall,
};
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::responses_routes::blocked::raised_error;
use crate::app::inference::failure_logging::FailureExit;
use crate::failure_hook::hook::FailureKey;
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::errors::ProxyHookError;
// ast-grep-ignore: no-long-names - the name LiteLLM's route calls it by
use crate::proxy_logging::state::route_hooks::post_call_response_headers_hook as headers_hook;
use crate::proxy_logging::state::route_hooks::{
    during_call_hook, post_call_failure_hook, post_call_success_hook, update_request_status,
};
use crate::proxy_logging::state::{FailureCall, ProxyLogging};
use crate::proxy_logging::stream_guardrails::stops::modify_failure;
use crate::routes::chat::call_hooks::{header_texts, overlay};

const NOT_AN_OBJECT: &str =
    "the post-call success hook answered a /v1/messages body that is no JSON object";

// ProxyLogging's hooks as B081's handler calls them around one /v1/messages call
pub(crate) struct ProxyMessagesHooks {
    pub(crate) logging: Arc<ProxyLogging>,
    // the server's tracker, where asyncio.create_task(update_request_status(...)) runs
    pub(crate) tasks: TaskTracker,
    // wraps the request's own state as the logging object the proxy-only failure log runs on
    pub(crate) failure: Arc<FailureExit>,
    pub(crate) detached_drains: Arc<AtomicUsize>,
}

#[async_trait]
impl MessagesHooks for ProxyMessagesHooks {
    fn prepare_stream(&self, state: &mut LoggingState) {
        state.parked.detached_drains = Some(Arc::clone(&self.detached_drains));
    }

    async fn during_call_hook(&self, call: DuringCall<'_>) -> Result<(), HookError> {
        let call_type = HookCallType::Known(CallType::AnthropicMessages);
        let hooked = during_call_hook(&self.logging, call.data, &call.key.auth, call_type).await;
        hooked.map_err(|error| hook_error(error, call.data))
    }

    fn update_request_status(&self, call_id: &str, status: &str) {
        let request_status = match status {
            "success" => RequestStatus::Success,
            "fail" => RequestStatus::Fail,
            unknown => {
                tracing::warn!(status = unknown, "LiteLLM writes no such request status");
                return;
            }
        };
        let logging = Arc::clone(&self.logging);
        let id = call_id.to_owned();
        drop(self.tasks.spawn(async move {
            update_request_status(&logging, &id, request_status).await;
        }));
    }

    async fn post_call_success_hook(&self, call: SuccessfulCall<'_>) -> Result<JsonMap, HookError> {
        let response = JsonValue::Object(call.body);
        let hooked =
            post_call_success_hook(&self.logging, call.data, &call.key.auth, response).await;
        let answered = hooked.map_err(|error| hook_error(error, call.data))?;
        let JsonValue::Object(body) = answered else {
            return Err(HookError::Other {
                message: NOT_AN_OBJECT.to_owned(),
            });
        };
        Ok(body)
    }

    // ast-grep-ignore: no-long-names - LiteLLM's hook name
    async fn post_call_response_headers_hook(
        &self,
        key: &MessagesKey,
        data: &JsonMap,
        body: Option<&JsonMap>,
        request_headers: &HeaderMap,
    ) -> Result<Option<HeaderMap>, HookError> {
        let response = body.map_or(JsonValue::Null, |answer| JsonValue::Object(answer.clone()));
        let received = header_texts(request_headers);
        let added = headers_hook(&self.logging, data, &key.auth, &response, Some(&received)).await;
        let mut headers = HeaderMap::new();
        overlay(&mut headers, added);
        Ok(Some(headers))
    }

    // anthropic_response awaits post_call_failure_hook and drops what it answers
    async fn post_call_failure_hook(&self, call: FailedCall<'_>) -> Result<(), HookError> {
        let error = raised(&call.exception)?;
        // the logging object LiteLLM's base_llm_response_processor.data still holds, None when the call never built one
        let logging = call.logging.map(|state| self.failure.logging(&state));
        let key = call.key;
        let mut request_data = call.data.clone();
        let failure_call = FailureCall {
            request_data: &mut request_data,
            error: &error,
            auth: &key.auth,
            key: FailureKey {
                request_route: key.request_route.clone(),
                team_id: team_id(&key.auth).map(str::to_owned),
                logged_key_metadata: JsonMap::new(),
            },
            error_type: None,
            // anthropic_endpoints passes no route, so the proxy-only failure log names IGNORE_THIS as LiteLLM's does
            route: None,
            traceback: None,
            logging,
        };
        let _replacement = post_call_failure_hook(&self.logging, failure_call).await;
        Ok(())
    }
}

// a ModifyResponseException carries the request it was raised on, and the blocked answer reports it
fn hook_error(error: ProxyHookError, data: &JsonMap) -> HookError {
    match error {
        ProxyHookError::Http { status, detail } => HookError::Http {
            status,
            detail: JsonValue::String(detail),
        },
        ProxyHookError::Proxy(exception) => HookError::Proxy(exception),
        ProxyHookError::GuardrailRaised {
            message, status, ..
        } => HookError::Http {
            status,
            detail: JsonValue::String(message),
        },
        ProxyHookError::ModifyResponse(modified) => {
            let blocked = convert::<JsonMap, RequestData>(data)
                .and_then(|request| modify_failure(*modified, &request));
            match blocked {
                Ok(failure) => HookError::ModifyResponse(Box::new(failure)),
                Err(unconverted) => HookError::Other {
                    message: unconverted.to_string(),
                },
            }
        }
        unmapped @ (ProxyHookError::SensitiveDataRoute(_)
        | ProxyHookError::RejectedRequest { .. }
        | ProxyHookError::Provider { .. }
        | ProxyHookError::Other(_)) => HookError::Other {
            message: unmapped.to_string(),
        },
    }
}

// the original_exception post_call_failure_hook receives, in the hook port's error type
fn raised(exception: &FailureException<'_>) -> Result<ProxyHookError, HookError> {
    match *exception {
        FailureException::ModifyResponse(failure) => {
            raised_error(failure).map_err(|error| HookError::Other {
                message: error.to_string(),
            })
        }
        FailureException::Proxy(proxy) => Ok(ProxyHookError::Proxy(Box::new(proxy.clone()))),
        // an HTTPException's detail is a string or a JSON value the hook reads as text
        FailureException::Http { status, detail } => Ok(ProxyHookError::Http {
            status,
            detail: detail
                .as_str()
                .map_or_else(|| detail.to_string(), str::to_owned),
        }),
        FailureException::Stream { status, .. } => {
            let message = exception.to_string();
            Ok(match status {
                Some(code) => ProxyHookError::Provider {
                    status: code,
                    message,
                },
                None => ProxyHookError::Other(message),
            })
        }
        FailureException::Other { message } => Ok(ProxyHookError::Other(message.to_owned())),
    }
}
