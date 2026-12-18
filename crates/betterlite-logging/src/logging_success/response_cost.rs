use std::str::FromStr as _;

use betterlite_models::decisions::Json;
use betterlite_models::price_fields::decimal_lexeme::parse_decimal_lexeme;
use futures_util::FutureExt as _;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use serde_json::Number;

use super::assembled::is_assembled_stream_success;
use super::delivery::{DeliveryPlan, global_loggers, plan_redaction};
use super::handler::{SuccessHandler, complete_stream, logging_event, stream_key};
use super::ports::SuccessCost;
use super::prepare::{Prepared, prepare, prepare_async};
use super::request_redaction::redact_stored_payload;
use super::types::{SuccessMode, SuccessRequest, SuccessResult};
use crate::dynamic_callbacks::DynamicCallbackLists;
use crate::dynamic_callbacks::filters::get_combined_callback_list;
use crate::fields::timestamps::with_fraction;
use crate::logging_metadata::projection::{CallState, surface_response_headers};
use crate::logging_state::LoggingState;
use crate::logging_state::events::{LoggingEvent, has_run_logging, should_run_logging};

mod tests;

// LiteLLM's _process_hidden_params_and_response_cost on a recognized non-streaming result
pub(super) fn apply_sync(
    handler: &SuccessHandler<'_>,
    state: &mut LoggingState,
    result: &SuccessResult,
) {
    let hidden = hidden_params(result);
    surface_headers(state, hidden);
    merge_hidden_params(state, hidden);
    resolve_cost_sync(handler.cost.as_deref(), state, result, hidden);
}

pub(super) async fn apply_async(
    handler: &SuccessHandler<'_>,
    state: &mut LoggingState,
    result: &SuccessResult,
) {
    let hidden = hidden_params(result);
    surface_headers(state, hidden);
    merge_hidden_params(state, hidden);
    resolve_cost_async(handler.cost.as_deref(), state, result, hidden).await;
}

// a typed result carries _hidden_params as an attribute; a dict result only has a key getattr never reads
fn hidden_params(result: &SuccessResult) -> Option<&Json> {
    let response = match result {
        SuccessResult::Chat(response)
        | SuccessResult::Embeddings(response)
        | SuccessResult::Chunk(response) => response,
        SuccessResult::Other(_) => return None,
    };
    match response {
        Json::Object(fields) => fields.get("_hidden_params"),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => None,
    }
}

fn surface_headers(state: &mut LoggingState, hidden: Option<&Json>) {
    if state
        .model_call_details
        .get("response_headers")
        .is_some_and(|existing| !matches!(existing, Json::Null))
    {
        return;
    }
    let mut projected = CallState::default();
    surface_response_headers(&mut projected, hidden);
    let Some(headers) = projected.response_headers else {
        return;
    };
    let entries: IndexMap<String, Json> = headers
        .into_iter()
        .map(|(name, value)| (name, Json::Text(value)))
        .collect();
    state
        .model_call_details
        .insert("response_headers".to_owned(), Json::Object(entries));
}

fn merge_hidden_params(state: &mut LoggingState, hidden: Option<&Json>) {
    let Some(Json::Object(fields)) = hidden else {
        return;
    };
    if fields.is_empty() {
        return;
    }
    let Some(Json::Object(params)) = state.model_call_details.get("litellm_params") else {
        return;
    };
    let mut updated = params.clone();
    insert_hidden_params(&mut updated, fields);
    state
        .model_call_details
        .insert("litellm_params".to_owned(), Json::Object(updated));
    insert_hidden_params(&mut state.litellm_params, fields);
}

fn insert_hidden_params(params: &mut IndexMap<String, Json>, hidden: &IndexMap<String, Json>) {
    match params.get("metadata") {
        None | Some(Json::Null) => {
            params.insert("metadata".to_owned(), Json::Object(IndexMap::new()));
        }
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => return,
        Some(Json::Object(_)) => {}
    }
    if let Some(Json::Object(metadata)) = params.get_mut("metadata") {
        metadata.insert("hidden_params".to_owned(), Json::Object(hidden.clone()));
    }
}

enum CostChoice<'hidden> {
    Zero,
    Hidden(&'hidden Json),
    Keep,
    Calculate,
}

fn choose_cost<'hidden>(
    state: &LoggingState,
    hidden: Option<&'hidden Json>,
) -> CostChoice<'hidden> {
    if state.model_call_details.get("cache_hit") == Some(&Json::Bool(true)) {
        return CostChoice::Zero;
    }
    if let Some(Json::Object(fields)) = hidden
        && let Some(cost) = fields.get("response_cost")
    {
        return CostChoice::Hidden(cost);
    }
    if keeps_existing_cost(state.model_call_details.get("response_cost")) {
        return CostChoice::Keep;
    }
    CostChoice::Calculate
}

fn keeps_existing_cost(existing: Option<&Json>) -> bool {
    match existing {
        None | Some(Json::Null) => false,
        Some(Json::Bool(value)) => *value,
        Some(Json::Number(number)) => match parse_decimal_lexeme(&number.to_string()) {
            Ok(value) => !value.is_zero(),
            Err(_error) => true,
        },
        Some(Json::Text(_) | Json::List(_) | Json::Object(_)) => true,
    }
}

fn apply_settled_choice(
    choice: CostChoice<'_>,
    port: Option<&dyn SuccessCost>,
    state: &mut LoggingState,
    result: &SuccessResult,
) -> bool {
    match choice {
        CostChoice::Zero => {
            set_response_cost(state, cost_json(Decimal::ZERO));
            true
        }
        CostChoice::Hidden(cost) => {
            set_response_cost(state, cost.clone());
            if let Some(cost_port) = port
                && let Json::Number(number) = cost
                && let Ok(parsed) = parse_decimal_lexeme(&number.to_string())
            {
                cost_port.hidden_cost(state, result, parsed);
            }
            true
        }
        CostChoice::Keep => true,
        CostChoice::Calculate => false,
    }
}

fn resolve_cost_sync(
    port: Option<&dyn SuccessCost>,
    state: &mut LoggingState,
    result: &SuccessResult,
    hidden: Option<&Json>,
) {
    let choice = choose_cost(state, hidden);
    if apply_settled_choice(choice, port, state, result) {
        return;
    }
    let Some(cost_port) = port else {
        seed_missing_cost(state);
        return;
    };
    let answer = cost_port.response_cost(state, result).now_or_never();
    match answer {
        Some(answer) => set_response_cost(state, answer.map_or(Json::Null, cost_json)),
        None => seed_missing_cost(state),
    }
}

async fn resolve_cost_async(
    port: Option<&dyn SuccessCost>,
    state: &mut LoggingState,
    result: &SuccessResult,
    hidden: Option<&Json>,
) {
    let choice = choose_cost(state, hidden);
    if apply_settled_choice(choice, port, state, result) {
        return;
    }
    let Some(cost_port) = port else {
        seed_missing_cost(state);
        return;
    };
    let answer = cost_port.response_cost(state, result).await;
    set_response_cost(state, answer.map_or(Json::Null, cost_json));
}

fn set_response_cost(state: &mut LoggingState, value: Json) {
    state
        .model_call_details
        .insert("response_cost".to_owned(), value);
}

fn seed_missing_cost(state: &mut LoggingState) {
    state
        .model_call_details
        .entry("response_cost".to_owned())
        .or_insert(Json::Null);
}

fn cost_json(value: Decimal) -> Json {
    match Number::from_str(&with_fraction(value).to_string()) {
        Ok(number) => Json::Number(number),
        Err(_error) => Json::Null,
    }
}

pub(super) fn begin_sync(
    handler: &SuccessHandler<'_>,
    state: &mut LoggingState,
    request: &SuccessRequest,
) -> Option<DeliveryPlan> {
    if !should_run_logging(state, LoggingEvent::SyncSuccess) {
        return None;
    }
    let prepared = prepare(handler, state, request)?;
    finish_begin(handler, state, prepared, SuccessMode::Sync)
}

pub(super) async fn begin_async(
    handler: &SuccessHandler<'_>,
    state: &mut LoggingState,
    request: &SuccessRequest,
) -> Option<DeliveryPlan> {
    let assembled = is_assembled_stream_success(state, &request.result);
    if !assembled && !should_run_logging(state, LoggingEvent::AsyncSuccess) {
        return None;
    }
    let prepared = prepare_async(handler, state, request).await?;
    finish_begin(handler, state, prepared, SuccessMode::Async)
}

fn finish_begin(
    handler: &SuccessHandler<'_>,
    state: &mut LoggingState,
    prepared: Prepared,
    mode: SuccessMode,
) -> Option<DeliveryPlan> {
    if state.model_call_details.contains_key(stream_key(mode)) {
        return None;
    }
    let complete = complete_stream(handler, state, &prepared, mode);
    let lists = DynamicCallbackLists::from(&state.dynamic_callbacks);
    let dynamic = match mode {
        SuccessMode::Sync => lists.success,
        SuccessMode::Async => lists.async_success,
    };
    let callbacks =
        get_combined_callback_list(dynamic.as_deref(), &global_loggers(handler.registry));
    let redaction = plan_redaction(state, handler.privacy, &callbacks, mode);
    if redaction.stored_payload_is_redacted() {
        redact_stored_payload(state);
    }
    has_run_logging(state, logging_event(mode));
    Some(DeliveryPlan {
        stream_event: state.stream == Some(true) && complete.is_none(),
        prepared,
        callbacks,
        redaction,
    })
}
