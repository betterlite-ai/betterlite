use std::sync::Arc;

use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::{CallType, hook_call_type::HookCallType};
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_wrapper::error::plain_error;

use super::{Answer, ImageResult};
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::handler_hooks::logging::{after_cancel, deferred, snapshot};
use crate::app::inference::router_routing::failure::class_failure;
use crate::app::inference::success_logging::{FullReply, SuccessExit};
use crate::messages_call::outcome::MessagesOutcome;
use crate::messages_call::{MessagesCallError, MessagesCallSteps};
use crate::routes::chat::call_hooks::{CallFailure, during_call};
use crate::state::ServerState;

// LiteLLM queues the served edit before gather can discard it (utils.py:2198-2207, common_request_processing.py:2629-2637).
pub(super) async fn called(
    pipeline: &MessagesCallSteps,
    server: &ServerState,
    answer: &mut Answer<'_>,
) -> ImageResult {
    let key = &answer.incoming.auth;
    let data = answer.data.clone();
    let call = pipeline.call(data, auth_is_proxy_admin(key), answer.logging.as_ref());
    let (Some(exit), Some(state)) = (&answer.exit, &answer.logging) else {
        return call.await.map_err(CallFailure::Call);
    };
    let mut completed = false;
    let served = async {
        let outcome = call.await?;
        completed = true;
        if let MessagesOutcome::Message { body, hidden } = &outcome {
            let full = full_reply(exit, body, hidden)?;
            if deferred(state) {
                answer.deferred = Some(full);
            } else if let Some(copy) = snapshot(Arc::clone(&exit.handler), state, &server.redactor)
            {
                exit.log_full_reply(&copy, full);
            } else {
                tracing::error!("could not isolate the edit's success log");
            }
        }
        Ok::<MessagesOutcome, MessagesCallError>(outcome)
    };
    let call_type = HookCallType::Known(CallType::AimageEdit);
    let hooks = &exit.proxy_logging;
    let result = during_call(hooks, key, call_type, &mut answer.data, served).await;
    if matches!(result, Err(CallFailure::Hook(_))) && !completed {
        answer.logging = after_cancel(exit, state, server).await;
        if answer.logging.is_none() {
            let error = plain_error("could not isolate the cancelled edit");
            return Err(CallFailure::Call(class_failure(&error)));
        }
    }
    result
}

fn full_reply(
    exit: &SuccessExit,
    body: &JsonMap,
    hidden: &JsonMap,
) -> Result<FullReply, MessagesCallError> {
    let answered_at = exit.handler.clock.now();
    let mut typed = body.clone();
    typed.insert(
        String::from("_hidden_params"),
        JsonValue::Object(hidden.clone()),
    );
    let logged = converted(typed).map_err(|class| class_failure(&class))?;
    Ok(FullReply {
        result: SuccessResult::Typed(logged),
        answered_at,
    })
}
