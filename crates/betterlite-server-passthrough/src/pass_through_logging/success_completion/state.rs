use betterlite_logging::fields::usage::Usage;
use betterlite_logging::fields::usage::project::usage_json;
use betterlite_logging::passthrough_logging_state::usage::{
    PassThroughCallState, UPSTREAM_REPORTED_USAGE_KEY, UpstreamReportedUsage,
};
use betterlite_logging::passthrough_stream_logging::object::StreamLoggingObject;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use serde_json::Number;

use crate::pass_through_logging::log_payload::PassthroughLogPayload;

pub const PAYLOAD_KEY: &str = "passthrough_logging_payload";
pub const RESPONSE_COST_KEY: &str = "response_cost";
pub const COMBINED_USAGE_KEY: &str = "combined_usage_object";

pub struct PassThroughRequestState {
    pub call: PassThroughCallState,
    pub payload: PassthroughLogPayload,
}

// LiteLLM's model_call_details writes: the payload first, then only the parts the call state holds.
pub fn record_on_logging_object(
    state: &PassThroughRequestState,
    logging_obj: &StreamLoggingObject,
) {
    let mut details = IndexMap::new();
    details.insert(PAYLOAD_KEY.to_owned(), state.payload.to_json());
    if let Some(cost) = state
        .call
        .response_cost
        .and_then(Number::from_f64)
        .map(Json::Number)
    {
        details.insert(RESPONSE_COST_KEY.to_owned(), cost);
    }
    if let Some(marker) = state.call.upstream_reported_usage.map(marker_json) {
        details.insert(UPSTREAM_REPORTED_USAGE_KEY.to_owned(), marker);
    }
    if let Some(usage) = state.call.combined_usage_total_tokens.map(combined_usage) {
        details.insert(COMBINED_USAGE_KEY.to_owned(), usage);
    }
    logging_obj.edit(&mut |logging| logging.model_call_details.append(&mut details));
}

// The dataclass LiteLLM stores under the marker key, as it serializes into the logging payload.
fn marker_json(usage: UpstreamReportedUsage) -> Json {
    let mut marker = IndexMap::new();
    marker.insert(
        RESPONSE_COST_KEY.to_owned(),
        usage
            .response_cost
            .and_then(Number::from_f64)
            .map_or(Json::Null, Json::Number),
    );
    marker.insert(
        "total_tokens".to_owned(),
        usage
            .total_tokens
            .map_or(Json::Null, |tokens| Json::Number(Number::from(tokens))),
    );
    Json::Object(marker)
}

fn combined_usage(total_tokens: i64) -> Json {
    usage_json(&Usage {
        prompt_tokens: 0,
        completion_tokens: 0,
        total_tokens,
        prompt_tokens_details: None,
        completion_tokens_details: None,
        server_tool_use: None,
        cost: None,
        extras: IndexMap::new(),
    })
}
