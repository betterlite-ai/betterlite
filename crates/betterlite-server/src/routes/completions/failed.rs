use std::sync::Arc;

use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_logging::logging_failure::FailureReport;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::api::llm_api_exception::LlmApiFailure;
use crate::app::inference::failure_logging::{FailureExit, HookStep, call_exception, hook_step};
use crate::failure_hook::hook::FailureKey;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::pre_call::failure::PreCallError;
use crate::proxy_logging::state::FailureCall as HookCall;
use crate::proxy_logging::state::route_hooks::post_call_failure_hook;
use crate::routes::chat::call_hooks::RouteCall;
use crate::server::logging_start::SuccessInputsError;

use super::CompletionState;
use super::error::{failure_answer, pre_call_failure, render};

// the route's failure exit for a stepped call, built by its first stepped request; a bare call logs no failure
pub(super) async fn step_failure(
    state: &CompletionState,
    call: &RouteCall<'_>,
) -> Result<Option<Arc<FailureExit>>, SuccessInputsError> {
    if call.stepped.is_none() {
        return Ok(None);
    }
    let exit = state
        .failure
        .get_or_try_init(|| async { FailureExit::for_server(&state.state).map(Arc::new) })
        .await?;
    Ok(Some(Arc::clone(exit)))
}

// atext_completion's except branch logs the failed call on the request's state; the handler then awaits post_call_failure_hook, drops what it answers and raises with the call id header alone
pub(super) async fn call_failed(
    error: DispatchError,
    call: &RouteCall<'_>,
    failure: Option<&FailureExit>,
) -> Response {
    let answer = failure_answer(error);
    if let (Some(step), Some(exit)) = (&call.stepped, failure) {
        // the text completion dispatch keeps no provider body, so the status alone classifies the exception
        let report = FailureReport {
            exception: Arc::new(call_exception(&answer.message, Some(answer.status), &[])),
            traceback: String::new(),
            start_time: None,
            // the instant the model call failed, stamped before a pending during-call hook was awaited
            end_time: Some(step.answered_at),
        };
        exit.log_call(&step.logging, report).await;
        let raised = ProxyHookError::Other(answer.message.clone());
        let hook = HookStep {
            data: &step.data,
            error: &raised,
            key: &step.hooks.key,
            route: None,
        };
        let logging = Some(exit.logging(&step.logging));
        let _replacement = Box::pin(hook_step(&exit.proxy_logging, hook, logging)).await;
    }
    render(&answer, Some(call.id), call.include_call_id)
}

// the except clause awaits post_call_failure_hook before it raises; a rejected step leaves no logging object, so the hook builds its own
pub(super) async fn pre_call_failed(
    state: &CompletionState,
    error: PreCallError,
    key: &UserAPIKeyAuth,
    path: &str,
) -> Response {
    let raised = ProxyHookError::from(&LlmApiFailure::from(error.failure.clone()));
    let mut data = error.data.clone();
    let hook = HookCall {
        request_data: &mut data,
        error: &raised,
        auth: key,
        key: FailureKey {
            // auth stamps the request path on the key, and the hook logs a proxy-only error only on an LLM API route
            request_route: Some(path.to_owned()),
            team_id: team_id(key).map(str::to_owned),
            logged_key_metadata: JsonMap::new(),
        },
        error_type: None,
        // the completion's except clause passes the hook no route
        route: None,
        traceback: None,
        logging: None,
    };
    let proxy_logging = &state.state.shared.proxy_logging;
    let _replacement = Box::pin(post_call_failure_hook(proxy_logging, hook)).await;
    pre_call_failure(error, state.include_call_id)
}
