use betterlite_models::call_helpers::response_metadata::{
    PhaseTiming, ResponseStamp, ResponseTiming, TimingMetrics, epoch_seconds, reprocessed_headers,
    response_timing_metrics, stamp_response_metadata,
};
use betterlite_models::decisions::{HiddenParams, Json};
use chrono::{DateTime, FixedOffset};
use serde::Deserialize;
use serde_json::json;

use betterlite_oracle_helper_api::helper::{Helper, HelperResult};

pub(crate) struct Op;

// response_timing_metrics over the window alone, or update_response_metadata on a ModelResponse when a stamp is given
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    window: Window,
    stamp: Option<Stamp>,
}

// what the stand-in logging object holds: model_call_details, its litellm_params metadata and caching_details
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Window {
    start: DateTime<FixedOffset>,
    end: DateTime<FixedOffset>,
    received_at: Option<DateTime<FixedOffset>>,
    windows: Option<Json>,
    llm_api_duration_ms: Option<f64>,
    cache: Option<Cache>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Cache {
    cache_hit: Option<bool>,
    cache_duration_ms: Option<f64>,
}

// the answer's hidden params, the logging object's durations and the kwargs set_hidden_params reads
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Stamp {
    detailed: bool,
    callback_duration_ms: f64,
    message_copy_duration_ms: f64,
    api_call_start: Option<DateTime<FixedOffset>>,
    call_id: String,
    model: Option<String>,
    hidden: HiddenParams,
    api_base: String,
    model_id: String,
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Input) -> HelperResult {
        let window = &input.window;
        let [start, end] = epoch_seconds([window.start, window.end]);
        let received_at = window.received_at.map(|moment| {
            let [seconds] = epoch_seconds([moment]);
            seconds
        });
        let cache_read_ms = window
            .cache
            .as_ref()
            .filter(|cache| cache.cache_hit == Some(true))
            .and_then(|cache| cache.cache_duration_ms);
        let timing = ResponseTiming {
            start,
            end,
            received_at,
            cache_read_ms,
            llm_api_duration_ms: window.llm_api_duration_ms,
            windows: window.windows.as_ref(),
        };
        let metrics = response_timing_metrics(&timing);
        let Some(stamp) = &input.stamp else {
            return Ok(json!({ "metrics": metrics }));
        };
        let window_start = received_at.unwrap_or(start);
        let mut hidden = stamp.hidden.clone();
        let keys_in = stamp_of(stamp, metrics, window.llm_api_duration_ms, window_start);
        stamp_response_metadata(&mut hidden, keys_in);
        let keys: Vec<&String> = hidden.keys().collect();
        Ok(json!({ "keys": keys, "hidden": hidden }))
    }
}

// set_hidden_params' values; the answer's own non-null response_cost is what _response_cost_calculator returns
fn stamp_of(
    stamp: &Stamp,
    timing: TimingMetrics,
    llm_api_duration_ms: Option<f64>,
    window_start: f64,
) -> ResponseStamp<'_> {
    let phases = llm_api_duration_ms
        .filter(|_| stamp.detailed)
        .map(|llm_api_ms| PhaseTiming {
            llm_api_ms,
            window_start,
            message_copy_ms: Some(stamp.message_copy_duration_ms),
            api_call_start: stamp.api_call_start.map(|moment| {
                let [seconds] = epoch_seconds([moment]);
                seconds
            }),
        });
    ResponseStamp {
        timing,
        callback_duration_ms: stamp.callback_duration_ms,
        phases,
        call_id: Some(&stamp.call_id),
        api_base: Some(Json::Text(stamp.api_base.clone())),
        model_id: Some(Json::Text(stamp.model_id.clone())),
        response_cost: stamp
            .hidden
            .get("response_cost")
            .cloned()
            .unwrap_or(Json::Null),
        additional_headers: Some(reprocessed_headers(&stamp.hidden)),
        model_name: stamp.model.as_deref(),
    }
}
