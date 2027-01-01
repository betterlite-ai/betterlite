use std::sync::Arc;

use betterlite_models::decisions::Json;
use chrono::{DateTime, FixedOffset};
use futures_util::FutureExt as _;

use super::handler::SuccessHandler;
use super::payload_state::set_standard_logging_object;
use super::recognized::{DELETE_CALL_TYPES, is_recognized_call_type};
use super::response_cost::{apply_async, seed_missing_cost};
use super::types::{SuccessRequest, SuccessResult};
use crate::callback_logger::event::GuardrailRequestSnapshot;
use crate::fields::payload::StandardLoggingPayload;
use crate::logging_state::LoggingState;
use crate::logging_state::events::update_completion_start_time;

pub struct Prepared {
    pub start_time: DateTime<FixedOffset>,
    pub end_time: DateTime<FixedOffset>,
    pub result: SuccessResult,
    pub guardrail_snapshot: Option<Arc<GuardrailRequestSnapshot>>,
}

// LiteLLM's _success_handler_helper_fn: timing, the call-detail markers and the standard payload
pub(super) fn prepare(
    handler: &SuccessHandler<'_>,
    state: &mut LoggingState,
    request: &SuccessRequest,
) -> Option<Prepared> {
    let prepared = collect(handler, state, request)?;
    let pending = prepare_step(handler, state, request, &prepared)
        .now_or_never()
        .is_none();
    if pending {
        seed_missing_cost(state);
        build_payload(handler, state, &prepared);
    }
    Some(prepared)
}

pub(super) async fn prepare_step(
    handler: &SuccessHandler<'_>,
    state: &mut LoggingState,
    request: &SuccessRequest,
    prepared: &Prepared,
) {
    if takes_step(state, request, &prepared.result) {
        apply_async(handler, state, &prepared.result).await;
        build_payload(handler, state, prepared);
    } else {
        store_without_step(state, request);
    }
}

pub(super) fn collect(
    handler: &SuccessHandler<'_>,
    state: &mut LoggingState,
    request: &SuccessRequest,
) -> Option<Prepared> {
    let start_time = request.start_time.unwrap_or(state.start_time);
    let end_time = request.end_time.unwrap_or_else(|| handler.clock.now());
    if state.completion_start_time.is_none() {
        update_completion_start_time(state, end_time);
    }
    state.model_call_details.insert(
        "log_event_type".to_owned(),
        Json::Text("successful_api_call".to_owned()),
    );
    state
        .model_call_details
        .insert("end_time".to_owned(), Json::Text(end_time.to_rfc3339()));
    state.model_call_details.insert(
        "cache_hit".to_owned(),
        request.cache_hit.map_or(Json::Null, Json::Bool),
    );
    let result = handler
        .stream_assembler
        .logged_result(state, request.result.clone())
        .inspect_err(|error| {
            tracing::warn!("[Non-Blocking] LiteLLM.Success_Call Error: {error}");
        })
        .ok()?;
    Some(Prepared {
        start_time,
        end_time,
        result,
        guardrail_snapshot: request.guardrail_snapshot.clone(),
    })
}

fn takes_step(state: &LoggingState, request: &SuccessRequest, result: &SuccessResult) -> bool {
    request.standard_logging_object.is_none()
        && state.stream != Some(true)
        && recognizes_service_call(state, result)
}

fn build_payload(handler: &SuccessHandler<'_>, state: &mut LoggingState, prepared: &Prepared) {
    let payload = handler.payload_builder.build(
        state,
        prepared.result.response(),
        prepared.start_time,
        prepared.end_time,
    );
    store_payload(state, payload.as_ref());
}

fn store_without_step(state: &mut LoggingState, request: &SuccessRequest) {
    if let Some(payload) = request.standard_logging_object.as_ref() {
        store_payload(state, Some(payload));
    } else if DELETE_CALL_TYPES.contains(&state.call_type.as_str()) && state.stream != Some(true) {
        // the delete's own answer, which builds no payload, replaces what a failed attempt stored
        store_payload(state, None);
    } else {
        state
            .model_call_details
            .entry("response_cost".to_owned())
            .or_insert(Json::Null);
    }
}

pub(super) fn store_payload(state: &mut LoggingState, payload: Option<&StandardLoggingPayload>) {
    if let Err(error) = set_standard_logging_object(state, payload) {
        tracing::warn!(%error, "the standard logging payload could not be stored");
    }
}

// LiteLLM builds nothing for a missing result or a DeleteResponseResult, a model it neither recognizes nor takes for a dict, and logs a plain dict or list no call type recognizes
fn recognizes_service_call(state: &LoggingState, result: &SuccessResult) -> bool {
    if matches!(result, SuccessResult::Other(Json::Null))
        || DELETE_CALL_TYPES.contains(&state.call_type.as_str())
    {
        return false;
    }
    is_recognized_call_type(result, &state.call_type)
        || matches!(
            result,
            SuccessResult::Other(Json::Object(_) | Json::List(_))
        )
}
