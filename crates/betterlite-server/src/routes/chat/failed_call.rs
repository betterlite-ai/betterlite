use betterlite_core::operation::CallResult;
use std::sync::Arc;

use crate::app::inference::sdk_hooks::selected::Selected;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::operation::chat::{ChatFailure, ChatResult};
use betterlite_error::openai::{
    OpenaiExceptionInput, body::OpenaiErrorBody, map_openai_sdk_status,
};
use betterlite_error::parse::extract_facts;
use betterlite_logging::logging_failure::FailureReport;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatError;
use betterlite_openai::files::error::StatusError;
use betterlite_openai::files::stream::flatten_headers;
use betterlite_provider::provider::Provider;
use betterlite_sdk::call_setup::hooks::failure_deployment_hook;
use betterlite_sdk::call_wrapper::error::plain_error;

use crate::api::llm_api_exception::convert::Raised;
use crate::api::llm_api_exception::{
    FailureCall, LlmApiAnswer, LlmApiFailure, PlainFailure, handle_llm_api_exception,
};
use crate::app::inference::failure_logging::{HookStep, call_exception, hook_step};
use crate::app::inference::sdk_hooks::chat::CALL;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::pre_call::failure::PreCallError;
use crate::state::ServerState;

use super::blocked::hook_answer;
use super::call_hooks::CallFailure;
use super::call_hooks::failure::{exception_response, failure_call_id};
use super::failure::{DispatchRaised, dispatch_failure, raised};
use super::headers::failure_headers;
use super::{CallContext, ChatRouteState, PreparedChat, Stepped};

mod tests;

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
    let mut plain = raised_failure(raised, call, deployment);
    if step.sdk.is_some() && !upstream.is_empty() {
        let redact = |value: String| call.errors.redactor.redact_internal_details(&value);
        if let Some(message) = extract_facts(&upstream, plain.status).message {
            plain.message = redact(message);
        }
        let status = StatusError::from_response(plain.status.unwrap_or(500), &upstream);
        plain.error_type = status.error_type.map(redact).or(plain.error_type.take());
        plain.param = status.param.map(redact).or(plain.param.take());
        plain.openai_code = status.code.map(redact);
    }
    let report = FailureReport {
        exception: Arc::new(call_exception(&plain.message, plain.status, &upstream)),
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
        let logging = Some(step.failure.logging(&step.hooked.logging));
        // LiteLLM's guardrail branches drop what the hook answers
        let _replacement = Box::pin(hook_step(&step.failure.proxy_logging, hook, logging)).await;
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
        DispatchRaised::Status(_) | DispatchRaised::Internal(_) => None,
    };
    let headers = failure_headers(chat_error, None, call.id, Some(deployment));
    let (status, error_type, param, message) = match raised {
        DispatchRaised::Route(route) => {
            let failed = route.failure(redactor, Provider::error_body(deployment));
            let message = redactor.redact_internal_details(&route.to_string());
            call.errors
                .log_normalized_error(&route, &message, failed.status);
            let error_type = redactor.redact_internal_details(&failed.error_type);
            let param = failed
                .param
                .map(|value| redactor.redact_internal_details(&value));
            (failed.status, error_type, param, message)
        }
        DispatchRaised::Status(rejected) => (
            rejected.status,
            rejected.error_type,
            rejected.param,
            rejected.message,
        ),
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

pub(super) async fn finish(
    sdk: Option<&Selected>,
    result: Result<CallResult, DispatchError>,
) -> Result<CallResult, DispatchError> {
    let Some(selected) = sdk else {
        return result;
    };
    if let Err(error) = &result {
        notify(selected, error).await;
    }
    let sent = result?;
    let CallResult::Chat(ChatResult::Completion(answer)) = sent else {
        return Ok(sent);
    };
    let completed = selected.answer(answer).await;
    let settled = completed.map_err(|error| ChatFailure::Internal {
        message: error.to_string(),
    })?;
    Ok(CallResult::Chat(settled))
}

async fn notify(sdk: &Selected, error: &DispatchError) {
    let class = if let DispatchError::Chat {
        source: ChatFailure::Route(ChatError::Provider { response }),
    } = error
    {
        let deployment = &sdk.gateway.deployment;
        let status = StatusError::from_response(response.status, &response.body);
        let message = extract_facts(&response.body, Some(status.status))
            .message
            .unwrap_or(status.message);
        map_openai_sdk_status(&OpenaiExceptionInput {
            model: deployment.litellm_model.clone(),
            custom_llm_provider: Provider::slug(deployment).to_owned(),
            error_str: message.clone(),
            status_code: Some(status.status),
            status_code_is_synthesized: false,
            message: Some(message.clone()),
            body: Some(OpenaiErrorBody {
                kind: status.error_type,
                param: status.param,
                code: status.code,
                message: Some(message),
                error: None,
            }),
        })
    } else {
        plain_error(&error.to_string())
    };
    failure_deployment_hook(&sdk.gateway.hooks.deployment, &sdk.request, &class, CALL).await;
}
