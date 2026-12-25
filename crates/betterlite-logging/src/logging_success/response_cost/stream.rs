use betterlite_models::decisions::Json;
use futures_util::FutureExt as _;
use rust_decimal::Decimal;

use super::{
    cost_json, hidden_params, merge_hidden_params, seed_missing_cost, set_response_cost,
    surface_headers,
};
use crate::logging_state::LoggingState;
use crate::logging_success::handler::SuccessHandler;
use crate::logging_success::types::{SuccessMode, SuccessResult};

// LiteLLM's assembled-stream branch: the complete response's headers, its cost, then the merge
pub(crate) async fn price_assembled(
    handler: &SuccessHandler<'_>,
    state: &mut LoggingState,
    complete: &Json,
    mode: SuccessMode,
) {
    let result = SuccessResult::Chat(complete.clone());
    let hidden = hidden_params(&result);
    surface_headers(state, hidden);
    stream_cost(handler, state, &result, mode).await;
    merge_stream_hidden_params(state, hidden);
}

// only the async body checks the cache flag; the sync calculator reads the stored one itself
async fn stream_cost(
    handler: &SuccessHandler<'_>,
    state: &mut LoggingState,
    result: &SuccessResult,
    mode: SuccessMode,
) {
    if mode == SuccessMode::Async
        && state.model_call_details.get("cache_hit") == Some(&Json::Bool(true))
    {
        set_response_cost(state, cost_json(Decimal::ZERO));
        return;
    }
    let Some(port) = handler.cost.as_deref() else {
        seed_missing_cost(state);
        return;
    };
    let answer = match mode {
        SuccessMode::Sync => port.response_cost(state, result).now_or_never(),
        SuccessMode::Async => Some(port.response_cost(state, result).await),
    };
    match answer {
        Some(cost) => set_response_cost(state, cost.map_or(Json::Null, cost_json)),
        None => seed_missing_cost(state),
    }
}

// the merge fills a copy's null cost with the log's and never touches the answer's own map
fn merge_stream_hidden_params(state: &mut LoggingState, hidden: Option<&Json>) {
    let Some(Json::Object(fields)) = hidden else {
        return;
    };
    if fields.is_empty() {
        return;
    }
    let mut copied = fields.clone();
    let logged = state
        .model_call_details
        .get("response_cost")
        .filter(|cost| !matches!(cost, Json::Null));
    if matches!(copied.get("response_cost"), None | Some(Json::Null))
        && let Some(cost) = logged
    {
        copied.insert("response_cost".to_owned(), cost.clone());
    }
    merge_hidden_params(state, Some(&Json::Object(copied)));
}
