use std::sync::PoisonError;

use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_error::proxy_model_not_found::{ProxyModelNotFoundError, route_endpoint};
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::ChatDeployment;

use crate::api::llm_api_exception::convert::RouteCallError;
use crate::api::llm_api_exception::{
    FailureCall, LlmApiAnswer, LlmApiFailure, handle_llm_api_exception, logged_model_id,
};
use crate::app::inference::failure_logging::{HookStep, hook_step};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::messages_call::MessagesCallError;
use crate::pre_call::failure::PreCallError;
use crate::state::ServerState;

use super::blocked::hook_answer;
use super::call_hooks::CallFailure;
use super::call_hooks::failure::{exception_response, failure_call_id};
use super::failure::dispatch_failure;
use super::{CallContext, ChatRouteState, PreparedChat, Stepped};

mod tests;

const ACOMPLETION: &str = "acompletion";

// chat_completion's except branches for a call that ran without the pre-call step: a call hook's error or the call's own
pub(super) fn call_failed(
    failure: CallFailure<DispatchError>,
    prepared: &PreparedChat,
    call: &CallContext<'_>,
    deployment: &ChatDeployment,
) -> Response {
    match failure {
        CallFailure::Hook(error) => hook_answer(error, &prepared.request, call),
        CallFailure::Call(error) => dispatch_failure(error, call, Some(deployment)),
    }
}

// route_request's raise: the router already logged each failed attempt on the request's state, so only _handle_llm_api_exception runs
pub(super) async fn routed_failure(
    error: MessagesCallError,
    step: &Stepped,
    call: &CallContext<'_>,
) -> Response {
    let mut raised = error;
    // ProxyModelNotFoundError formats the null model the pre-call step wrote as Python's None
    if let MessagesCallError::NotFound(missing) = &mut raised {
        if step
            .hooked
            .data
            .get("model")
            .is_some_and(JsonValue::is_null)
        {
            let route = route_endpoint(ACOMPLETION).unwrap_or(ACOMPLETION);
            *missing = ProxyModelNotFoundError::new(route, "None", true);
        }
        missing.detail.error = call
            .errors
            .redactor
            .redact_internal_details(&missing.detail.error);
    }
    let mut failure = LlmApiFailure::from(RouteCallError {
        route_type: ACOMPLETION,
        error: raised,
    });
    // the provider's type and param reach the client masked, as its message does
    if let LlmApiFailure::Other(plain) = &mut failure {
        let redactor = &call.errors.redactor;
        let masked = |text: &str| redactor.redact_internal_details(text);
        plain.error_type = plain.error_type.as_deref().map(masked);
        plain.param = plain.param.as_deref().map(masked);
    }
    let answer = Box::pin(route_step(failure, step, call, None)).await;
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
        let logging = Some(step.failure.logging(&step.hooked.logging));
        // LiteLLM's guardrail branches drop what the hook answers
        let _replacement = Box::pin(hook_step(&step.failure.proxy_logging, hook, logging)).await;
        return hook_answer(error, request, call);
    }
    let failure = LlmApiFailure::from(error);
    let model_id = deployment.map(|picked| picked.model_id.as_str());
    let answer = Box::pin(route_step(failure, step, call, model_id)).await;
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
    model_id: Option<&str>,
) -> LlmApiAnswer {
    let server = &step.server;
    let logged = logged_model_id(
        &step
            .hooked
            .logging
            .lock()
            .unwrap_or_else(PoisonError::into_inner),
    );
    let failure_call = FailureCall {
        key: &step.hooked.hooks.key,
        data: step.hooked.data.clone(),
        call_id: Some(call.id),
        model_id: model_id.or(logged.as_deref()),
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
