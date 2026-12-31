use axum::http::HeaderMap;
use axum::response::Response;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::operation::CallResult;
use betterlite_core::operation::chat::{ChatCompletionAnswer, ChatResult, ChatStreamAnswer};
use betterlite_error::proxy_exception::openai_error_type_for;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::error::{CallError, class_status};
use chrono::Utc;

use super::cached::{Cached, cached_chat, replayed_frames};
use super::call_hooks::CallFailure;
use super::failed_call::call_failed;
use super::{CallContext, ChatRouteState, PreparedChat, execute_chat, finish};
use crate::app::inference::sdk_hooks::selected::select;

pub(super) async fn attempt(
    state: &ChatRouteState,
    mut prepared: PreparedChat,
    deployment: &ChatDeployment,
    call: &CallContext<'_>,
) -> Response {
    let Some(step) = &mut prepared.stepped else {
        return Box::pin(execute_chat(state, prepared, deployment, call)).await;
    };
    let selected = match select(step, deployment).await {
        Ok(value) => value,
        Err(error) => {
            let failure = CallFailure::Call(rejected(&error));
            return Box::pin(call_failed(failure, &prepared, call, deployment)).await;
        }
    };
    let pending = match cached_chat(state, prepared, deployment, call).await {
        Cached::Answered(response) => return response,
        Cached::Call(pending) => pending,
    };
    let mut routed = *pending;
    let (Some(target), Some(current)) = (selected, &mut routed.stepped) else {
        return Box::pin(execute_chat(state, routed, deployment, call)).await;
    };
    let hooked = &mut current.hooked;
    current
        .exit
        .defer_for_guardrails(&hooked.logging, routed.request.stream)
        .await;
    hooked.prepare_chat_log();
    let stamped = async {
        let answer = target.send(deployment).await;
        hooked.answered_at = Utc::now().fixed_offset();
        answer
            .map_err(|error| rejected(&error))
            .and_then(|outcome| result(outcome, call))
    };
    let sent = hooked
        .hooks
        .during(&mut hooked.data, call.id, stamped)
        .await;
    Box::pin(finish(state, routed, deployment, call, sent)).await
}

fn result(outcome: CallOutcome, call: &CallContext<'_>) -> Result<CallResult, DispatchError> {
    let elapsed = call.started.elapsed();
    let answer = match outcome {
        CallOutcome::Response(mut body) => {
            if let Json::Object(fields) = &mut body {
                fields.shift_remove("_hidden_params");
            }
            ChatResult::Completion(ChatCompletionAnswer {
                body: serde_json::to_vec(&body)
                    .map_err(|_error| DispatchError::NotBuilt { entry: "chat" })?,
                upstream_headers: HeaderMap::new(),
                upstream_time: elapsed,
            })
        }
        CallOutcome::ChatStream(stream) => {
            let Json::List(chunks) = stream.model_response else {
                return Err(DispatchError::NotBuilt { entry: "chat" });
            };
            let events = chunks
                .into_iter()
                .filter_map(|chunk| {
                    let Json::Object(mut event) = chunk else {
                        return None;
                    };
                    event.shift_remove("_hidden_params");
                    Some(event)
                })
                .collect::<Vec<_>>();
            ChatResult::Stream(ChatStreamAnswer {
                body: replayed_frames(&events),
                upstream_headers: HeaderMap::new(),
                upstream_time: elapsed,
            })
        }
        CallOutcome::ResponsesStream(_) => return Err(DispatchError::NotBuilt { entry: "chat" }),
    };
    Ok(CallResult::Chat(answer))
}

fn rejected(error: &CallError) -> DispatchError {
    let status = class_status(&error.class).unwrap_or(500);
    DispatchError::Rejected {
        status,
        error_type: openai_error_type_for(status).to_owned(),
        param: None,
        code: status.to_string(),
        message: error.to_string(),
    }
}
