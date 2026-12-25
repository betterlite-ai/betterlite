use std::sync::Arc;

use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_error::parse::extract_facts;
use betterlite_error::status::status_error_class;
use betterlite_logging::logging_failure::FailureReport;
use betterlite_logging::logging_metadata::exception::{ExceptionFacts, failure_facts};
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatError;
use betterlite_openai::files::stream::flatten_headers;
use betterlite_sdk::call_wrapper::error::class_name;

use crate::api::llm_api_exception::convert::Raised;
use crate::api::llm_api_exception::{
    FailureCall, LlmApiAnswer, LlmApiFailure, PlainFailure, handle_llm_api_exception,
};
use crate::app::inference::failure_logging::HookStep;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::pre_call::failure::PreCallError;
use crate::state::ServerState;

use super::blocked::hook_answer;
use super::call_hooks::CallFailure;
use super::call_hooks::failure::{exception_response, failure_call_id};
use super::failure::{DispatchRaised, dispatch_failure, raised};
use super::headers::failure_headers;
use super::{CallContext, ChatRouteState, PreparedChat, Stepped};

// LiteLLM names a provider's exception after the openai SDK it raised through
const EXCEPTION_PROVIDER: &str = "openai";

// chat_completion's except branches for what ended the routed call: a call hook's error or the call's own
pub(super) async fn call_failed(
    failure: CallFailure<DispatchError>,
    prepared: &PreparedChat,
    call: &CallContext<'_>,
    deployment: &ChatDeployment,
) -> Response {
    let Some(step) = prepared.stepped.as_ref() else {
        return match failure {
            CallFailure::Hook(error) => hook_answer(error, &prepared.request, call),
            CallFailure::Call(error) => dispatch_failure(error, call, Some(deployment)),
        };
    };
    match failure {
        CallFailure::Hook(error) => {
            Box::pin(hook_failed(
                error,
                step,
                &prepared.request,
                call,
                Some(deployment),
            ))
            .await
        }
        CallFailure::Call(error) => Box::pin(logged_failure(error, step, call, deployment)).await,
    }
}

// the wrapper logs the failed call on the request's state before _handle_llm_api_exception answers it
async fn logged_failure(
    error: DispatchError,
    step: &Stepped,
    call: &CallContext<'_>,
    deployment: &ChatDeployment,
) -> Response {
    let raised = raised(error);
    let upstream = if let DispatchRaised::Route(ChatError::Provider { response }) = &raised {
        response.body.clone()
    } else {
        Vec::new()
    };
    let plain = raised_failure(raised, call, deployment);
    let report = FailureReport {
        exception: Arc::new(call_exception(&plain, &upstream)),
        traceback: String::new(),
        start_time: None,
        // the instant the model call failed, stamped before a pending during-call hook was awaited
        end_time: Some(step.hooked.answered_at),
    };
    step.failure.log_call(&step.hooked.logging, report).await;
    let failure = LlmApiFailure::Other(Box::new(plain));
    let answer = Box::pin(route_step(failure, step, call, Some(deployment))).await;
    rendered(answer, call.id, call.include_in_body)
}

// a call hook's error: the guardrail branches run post_call_failure_hook and answer the block, any other error goes through _handle_llm_api_exception
pub(super) async fn hook_failed(
    error: ProxyHookError,
    step: &Stepped,
    request: &ChatRequest,
    call: &CallContext<'_>,
    deployment: Option<&ChatDeployment>,
) -> Response {
    if matches!(
        error,
        ProxyHookError::ModifyResponse(_) | ProxyHookError::RejectedRequest { .. }
    ) {
        let hook = HookStep {
            data: &step.hooked.data,
            error: &error,
            key: &step.hooked.hooks.key,
            route: Some(step.parts.uri.path()),
        };
        // LiteLLM's guardrail branches drop what the hook answers
        let _replacement = Box::pin(step.failure.hook(hook, &step.hooked.logging)).await;
        return hook_answer(error, request, call);
    }
    let failure = LlmApiFailure::from(error);
    let answer = Box::pin(route_step(failure, step, call, deployment)).await;
    rendered(answer, call.id, call.include_in_body)
}

// a pre-call rejection has no logging object yet, so the failure hook builds one as LiteLLM's no-object branch does
pub(super) async fn pre_call_failed(
    state: &ChatRouteState,
    error: PreCallError,
    key: &UserAPIKeyAuth,
    server: &ServerState,
) -> Response {
    let id = failure_call_id(&error);
    let call = FailureCall {
        key,
        data: error.data,
        call_id: Some(id.as_str()),
        model_id: None,
        version: None,
        redactor: &state.errors.redactor,
        notices: &server.proxy_diagnostics.notices,
        timing: server.config.sections.detailed_timing,
        logging: None,
    };
    let failure = LlmApiFailure::from(error.failure);
    let proxy_logging = &server.shared.proxy_logging;
    let answer = Box::pin(handle_llm_api_exception(failure, call, proxy_logging)).await;
    rendered(answer, &id, state.include_call_id)
}

// _handle_llm_api_exception over the hooked request data, with the request's own state as the failure hook's logging object
async fn route_step(
    failure: LlmApiFailure,
    step: &Stepped,
    call: &CallContext<'_>,
    deployment: Option<&ChatDeployment>,
) -> LlmApiAnswer {
    let server = &step.server;
    let failure_call = FailureCall {
        key: &step.hooked.hooks.key,
        data: step.hooked.data.clone(),
        call_id: Some(call.id),
        model_id: deployment.map(|picked| picked.model_id.as_str()),
        version: None,
        redactor: &call.errors.redactor,
        notices: &server.proxy_diagnostics.notices,
        timing: server.config.sections.detailed_timing,
        logging: Some(step.failure.logging(&step.hooked.logging)),
    };
    let proxy_logging = &step.failure.proxy_logging;
    Box::pin(handle_llm_api_exception(
        failure,
        failure_call,
        proxy_logging,
    ))
    .await
}

// the route raises what the handler answered: openai_exception_handler answers a ProxyException, FastAPI's handler an HTTPException
fn rendered(answer: LlmApiAnswer, call_id: &str, include_call_id: bool) -> Response {
    match answer {
        LlmApiAnswer::Proxy(exception) => {
            exception_response(&exception, Some(call_id), include_call_id)
        }
        LlmApiAnswer::Status(status) => status.into_response(),
    }
}

// the attributes _handle_llm_api_exception reads off what the call raised; its headers are the ones a chat failure answer carries
fn raised_failure(
    raised: DispatchRaised,
    call: &CallContext<'_>,
    deployment: &ChatDeployment,
) -> PlainFailure {
    let redactor = &call.errors.redactor;
    let chat_error = match &raised {
        DispatchRaised::Route(route) => Some(route),
        DispatchRaised::Status { .. } | DispatchRaised::Internal(_) => None,
    };
    let headers = failure_headers(chat_error, None, call.id, Some(deployment));
    let (status, error_type, param, message) = match raised {
        DispatchRaised::Route(route) => {
            let failed = route.failure(redactor);
            let message = route.to_string();
            let redacted = redactor.redact_internal_details(&message);
            call.errors
                .log_normalized_error(&route, &redacted, failed.status);
            (failed.status, failed.error_type, failed.param, message)
        }
        DispatchRaised::Status {
            status,
            error_type,
            param,
            message,
        } => (status, error_type, param, message),
        DispatchRaised::Internal(message) => (
            StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
            "internal_server_error".to_owned(),
            None,
            message,
        ),
    };
    let mut plain = PlainFailure::from(Raised {
        status: Some(status),
        message,
    });
    plain.error_type = Some(error_type);
    plain.param = param;
    plain.headers = flatten_headers(&headers).into_iter().collect();
    plain
}

// the LiteLLM class of the call's exception, which the failure payload, the metrics and the cooldown read
fn call_exception(plain: &PlainFailure, upstream: &[u8]) -> ExceptionFacts {
    let facts = extract_facts(upstream, plain.status);
    let class = status_error_class(&facts, &plain.message, EXCEPTION_PROVIDER, None, None);
    let name = class.as_ref().map_or("Exception", class_name);
    failure_facts(name, plain.message.clone(), plain.status)
}
