use std::sync::{Arc, Mutex};

use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::{CallType, hook_call_type::HookCallType};
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_sdk::call_wrapper::error::plain_error;

use super::{Answer, ImageResult};
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::handler_hooks::logging::{deferred, snapshot};
use crate::app::inference::handler_hooks::with_hidden;
use crate::app::inference::router_routing::failure::class_failure;
use crate::app::inference::success_logging::{FullReply, SuccessExit};
use crate::messages_call::outcome::MessagesOutcome;
use crate::messages_call::{MessagesCallError, MessagesCallSteps};
use crate::routes::chat::call_hooks::{CallFailure, RouteHooks};
use crate::state::ServerState;

// LiteLLM queues the served edit before gather can discard it (utils.py:2198-2207, common_request_processing.py:2629-2637).
pub(super) async fn called(
    pipeline: &MessagesCallSteps,
    server: &ServerState,
    answer: &mut Answer<'_>,
) -> ImageResult {
    let key = &answer.incoming.auth;
    let data = answer.data.clone();
    let shared = answer.logging.as_ref().map(|log| &log.state);
    let call = pipeline.call(data, auth_is_proxy_admin(key), shared);
    let (Some(exit), Some(state)) = (&answer.exit, shared) else {
        return call.await.map_err(CallFailure::Call);
    };
    let mut completed = false;
    let logged_call = async {
        let outcome = call.await?;
        completed = true;
        record_reply(&outcome, exit, state, server, &mut answer.deferred)?;
        Ok::<MessagesOutcome, MessagesCallError>(outcome)
    };
    let call_type = HookCallType::Known(CallType::AimageEdit);
    let hooks = &exit.proxy_logging;
    let result =
        RouteHooks::during_call(hooks, key, call_type, &mut answer.data, logged_call).await;
    if matches!(result, Err(CallFailure::Hook(_)))
        && !completed
        && let Some(log) = &mut answer.logging
        && !log.after_cancel(exit, server).await
    {
        answer.logging = None;
        let error = plain_error("could not isolate the cancelled edit");
        return Err(CallFailure::Call(class_failure(&error)));
    }
    result
}

fn record_reply(
    outcome: &MessagesOutcome,
    exit: &SuccessExit,
    state: &Mutex<LoggingState>,
    server: &ServerState,
    pending: &mut Option<FullReply>,
) -> Result<(), MessagesCallError> {
    let MessagesOutcome::Message { body, hidden } = outcome else {
        return Ok(());
    };
    let typed = with_hidden(JsonValue::Object(body.clone()), hidden);
    let logged = converted(typed).map_err(|class| class_failure(&class))?;
    let full = FullReply {
        result: SuccessResult::Typed(logged),
        answered_at: exit.handler.clock.now(),
    };
    if deferred(state) {
        *pending = Some(full);
    } else if let Some(copy) = snapshot(Arc::clone(&exit.handler), state, &server.redactor) {
        exit.log_full_reply(&copy, full);
    } else {
        tracing::error!("could not isolate the edit's success log");
    }
    Ok(())
}
