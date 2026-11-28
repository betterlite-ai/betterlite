use betterlite_logging::fields::usage::Usage;
use betterlite_logging::fields::usage::project::usage_json;
use betterlite_logging::passthrough_logging_state::usage::{
    PassThroughCallState, UPSTREAM_REPORTED_USAGE_KEY, UpstreamReportedUsage,
};
use betterlite_logging::passthrough_stream_logging::object::StreamLoggingObject;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use serde_json::Number;

use crate::passthrough::PassthroughLogPayload;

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
    let payload = state.payload.to_json();
    let response_cost = state.call.response_cost.map(number_json);
    let reported = state.call.upstream_reported_usage.map(marker_json);
    let combined = state.call.combined_usage_total_tokens.map(combined_usage);
    logging_obj.edit(&mut |logging| {
        logging
            .model_call_details
            .insert(PAYLOAD_KEY.to_owned(), payload);
        if let Some(cost) = response_cost {
            logging
                .model_call_details
                .insert(RESPONSE_COST_KEY.to_owned(), cost);
        }
        if let Some(marker) = reported {
            logging
                .model_call_details
                .insert(UPSTREAM_REPORTED_USAGE_KEY.to_owned(), marker);
        }
        if let Some(usage) = combined {
            logging
                .model_call_details
                .insert(COMBINED_USAGE_KEY.to_owned(), usage);
        }
    });
}

pub(super) fn number_json(value: f64) -> Json {
    Number::from_f64(value).map_or(Json::Null, Json::Number)
}

// The dataclass LiteLLM stores under the marker key, as it serializes into the logging payload.
fn marker_json(usage: UpstreamReportedUsage) -> Json {
    let mut marker = IndexMap::new();
    marker.insert(
        RESPONSE_COST_KEY.to_owned(),
        usage.response_cost.map_or(Json::Null, number_json),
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
        total_tokens,
        ..Usage::default()
    })
}
