use std::str::FromStr as _;

use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;
use rust_decimal::Decimal;
use serde_json::Number;

use crate::call_helpers::headers::{
    AdditionalHeaders, HeaderSource, TrustedHeaders, process_response_headers,
};
use crate::decisions::{HiddenParams, Json};

mod tests;

pub type TimingMetrics = IndexMap<String, f64>;

pub const RESPONSE_MS: &str = "_response_ms";
pub const OVERHEAD_MS: &str = "litellm_overhead_time_ms";

// What response_timing_metrics reads, every moment in epoch seconds as datetime.timestamp() answers it
pub struct ResponseTiming<'timing> {
    pub start: f64,
    pub end: f64,
    // the proxy's litellm_received_at, which anchors the window when the request carries it
    pub received_at: Option<f64>,
    // caching_details' cache_duration_ms, set only on a cache hit
    pub cache_read_ms: Option<f64>,
    pub llm_api_duration_ms: Option<f64>,
    pub windows: Option<&'timing Json>,
}

// LITELLM_DETAILED_TIMING's inputs, given only when the flag is on and the provider call's duration is known
pub struct PhaseTiming {
    pub llm_api_ms: f64,
    pub window_start: f64,
    pub message_copy_ms: Option<f64>,
    pub api_call_start: Option<f64>,
}

// update_response_metadata's keys; a None keeps the value the map already holds
pub struct ResponseStamp<'stamp> {
    pub timing: TimingMetrics,
    pub callback_duration_ms: f64,
    pub phases: Option<PhaseTiming>,
    pub call_id: Option<&'stamp str>,
    pub api_base: Option<Json>,
    pub model_id: Option<Json>,
    pub response_cost: Json,
    pub additional_headers: Option<AdditionalHeaders>,
    pub model_name: Option<&'stamp str>,
}

// datetime.timestamp() on aware datetimes: each whole microsecond count over a million, rounded once
#[must_use]
pub fn epoch_seconds<const COUNT: usize>(times: [DateTime<FixedOffset>; COUNT]) -> [f64; COUNT] {
    times.map(|time| {
        let exact = Decimal::new(time.timestamp_micros(), 6);
        f64::from_str(&exact.to_string()).unwrap_or_default()
    })
}

// response_timing_metrics with include_overhead, the only value the wrapper's call sites pass
#[must_use]
pub fn response_timing_metrics(timing: &ResponseTiming<'_>) -> TimingMetrics {
    let window_start = timing.received_at.unwrap_or(timing.start);
    let total = window_start
        .mul_add(-1.0_f64, timing.end)
        .mul_add(1000.0_f64, 0.0_f64);
    let mut metrics = TimingMetrics::new();
    metrics.insert(RESPONSE_MS.to_owned(), total);
    let overhead = match (timing.cache_read_ms, timing.llm_api_duration_ms) {
        // LiteLLM rounds only the provider overhead, so the cache read's difference stays exact
        (Some(cache_read), _) => Some(cache_read.mul_add(-1.0_f64, total)),
        (None, Some(llm_api)) => {
            let windowed = if timing.received_at.is_some() {
                union_ms(timing.windows, window_start, timing.end)
            } else {
                None
            };
            Some(round_places(
                windowed.unwrap_or(llm_api).mul_add(-1.0_f64, total),
            ))
        }
        (None, None) => None,
    };
    if let Some(value) = overhead {
        metrics.insert(OVERHEAD_MS.to_owned(), value);
    }
    metrics
}

// set_timing_metrics then set_hidden_params: dict.update keeps a present key where it stands
pub fn stamp_response_metadata(hidden: &mut HiddenParams, stamp: ResponseStamp<'_>) {
    let total = stamp.timing.get(RESPONSE_MS).copied();
    for (name, value) in stamp.timing {
        hidden.insert(
            name,
            Number::from_f64(value).map_or(Json::Null, Json::Number),
        );
    }
    hidden.extend(rounded_timings(
        stamp.callback_duration_ms,
        stamp.phases.as_ref(),
        total,
    ));
    let call_id = stamp
        .call_id
        .map_or(Json::Null, |id| Json::Text(id.to_owned()));
    hidden.insert("litellm_call_id".to_owned(), call_id);
    if let Some(api_base) = stamp.api_base {
        hidden.insert("api_base".to_owned(), api_base);
    }
    if let Some(model_id) = stamp.model_id {
        hidden.insert("model_id".to_owned(), model_id);
    }
    hidden.insert("response_cost".to_owned(), stamp.response_cost);
    if let Some(headers) = stamp.additional_headers {
        hidden.insert("additional_headers".to_owned(), Json::Object(headers));
    }
    let model_name = stamp
        .model_name
        .map_or(Json::Null, |name| Json::Text(name.to_owned()));
    hidden.insert("litellm_model_name".to_owned(), model_name);
}

// set_hidden_params' additional_headers: the map's own run through process_response_headers again, the internal headers kept
#[must_use]
pub fn reprocessed_headers(hidden: &HiddenParams) -> AdditionalHeaders {
    let entries = match hidden.get("additional_headers") {
        Some(Json::Object(entries)) => entries.clone(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => AdditionalHeaders::new(),
    };
    process_response_headers(HeaderSource::Internal(&TrustedHeaders { entries }))
}

// set_timing_metrics' rounded keys: callback_duration_ms, then the detailed phases
fn rounded_timings(
    callback_ms: f64,
    phases: Option<&PhaseTiming>,
    total_ms: Option<f64>,
) -> HiddenParams {
    let rounded =
        |value: f64| Number::from_f64(round_places(value)).map_or(Json::Null, Json::Number);
    let mut entries = HiddenParams::new();
    entries.insert("callback_duration_ms".to_owned(), rounded(callback_ms));
    let (Some(phase), Some(total)) = (phases, total_ms) else {
        return entries;
    };
    entries.insert("timing_llm_api_ms".to_owned(), rounded(phase.llm_api_ms));
    if let Some(copy_ms) = phase.message_copy_ms {
        entries.insert("timing_message_copy_ms".to_owned(), rounded(copy_ms));
    }
    let Some(call_start) = phase.api_call_start else {
        return entries;
    };
    let pre_ms = phase
        .window_start
        .mul_add(-1.0_f64, call_start)
        .mul_add(1000.0_f64, 0.0_f64);
    entries.insert("timing_pre_processing_ms".to_owned(), rounded(pre_ms));
    let post_ms = phase
        .llm_api_ms
        .mul_add(-1.0_f64, pre_ms.mul_add(-1.0_f64, total));
    // max(post_ms, 0) answers the integer 0 when the phases overrun the total
    let post = if post_ms < 0.0_f64 {
        Json::Number(Number::from(0_u8))
    } else {
        rounded(post_ms)
    };
    entries.insert("timing_post_processing_ms".to_owned(), post);
    entries
}

// _union_duration_ms: the windows clipped to the bounds, overlaps merged, summed in ms
fn union_ms(windows: Option<&Json>, lower: f64, upper: f64) -> Option<f64> {
    let Some(Json::List(listed)) = windows else {
        return None;
    };
    let mut clipped: Vec<(f64, f64)> = listed
        .iter()
        .filter_map(|window| clip(window, lower, upper))
        .collect();
    if clipped.is_empty() {
        return None;
    }
    clipped.sort_by(|left, right| {
        left.0
            .total_cmp(&right.0)
            .then_with(|| left.1.total_cmp(&right.1))
    });
    let mut merged: Vec<(f64, f64)> = Vec::with_capacity(clipped.len());
    for (start, end) in clipped {
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            Some(_) | None => merged.push((start, end)),
        }
    }
    let seconds = merged.iter().fold(0.0_f64, |sum, &(start, end)| {
        start.mul_add(-1.0_f64, end).mul_add(1.0_f64, sum)
    });
    Some(seconds.mul_add(1000.0_f64, 0.0_f64))
}

fn clip(window: &Json, lower: f64, upper: f64) -> Option<(f64, f64)> {
    let Json::List(pair) = window else {
        return None;
    };
    let [Json::Number(first), Json::Number(second)] = pair.as_slice() else {
        return None;
    };
    let start = lower.max(first.as_f64()?);
    let end = upper.min(second.as_f64()?);
    (start < end).then_some((start, end))
}

// round(x, 4): Python rounds the exact binary value half to even and reads the digits back
fn round_places(value: f64) -> f64 {
    let Some(exact) = Decimal::from_f64_retain(value) else {
        return value;
    };
    f64::from_str(&exact.round_dp(4).to_string()).unwrap_or(value)
}
