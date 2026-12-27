#![cfg(test)]

use chrono::DateTime;
use rstest::rstest;
use serde_json::Number;

use super::{
    OVERHEAD_MS, PhaseTiming, RESPONSE_MS, ResponseStamp, ResponseTiming, TimingMetrics,
    epoch_seconds, reprocessed_headers, response_timing_metrics, stamp_response_metadata,
};
use crate::call_helpers::headers::AdditionalHeaders;
use crate::decisions::{HiddenParams, Json};

fn windows(source: &str) -> Json {
    serde_json::from_str(source).unwrap()
}

fn timing(start: f64, end: f64) -> ResponseTiming<'static> {
    ResponseTiming {
        start,
        end,
        received_at: None,
        cache_read_ms: None,
        llm_api_duration_ms: None,
        windows: None,
    }
}

fn metrics(entries: &[(&str, f64)]) -> TimingMetrics {
    entries
        .iter()
        .map(|(name, value)| ((*name).to_owned(), *value))
        .collect()
}

fn number(value: f64) -> Json {
    Json::Number(Number::from_f64(value).unwrap())
}

fn stamp(entries: TimingMetrics, phases: Option<PhaseTiming>) -> ResponseStamp<'static> {
    ResponseStamp {
        timing: entries,
        callback_duration_ms: 0.0_f64,
        phases,
        call_id: Some("call-1"),
        api_base: None,
        model_id: None,
        response_cost: Json::Null,
        additional_headers: None,
        model_name: Some("gpt-4o"),
    }
}

#[test]
fn epoch_seconds_reads_the_microseconds_once() {
    let time = DateTime::parse_from_rfc3339("2026-01-01T00:00:00.123456+00:00").unwrap();
    let expected: f64 = "1767225600.123456".parse().unwrap();
    let [seconds] = epoch_seconds([time]);
    assert_eq!(seconds.to_bits(), expected.to_bits());
}

#[test]
fn receive_anchored_windows_merge_the_overlap_and_drop_the_outside_one() {
    let recorded = windows("[[1000.125, 1000.5], [1000.25, 1000.75], [1002.0, 1003.0]]");
    let mut anchored = timing(1000.25_f64, 1001.0_f64);
    anchored.received_at = Some(1000.0_f64);
    anchored.llm_api_duration_ms = Some(400.0_f64);
    anchored.windows = Some(&recorded);
    let expected = metrics(&[(RESPONSE_MS, 1000.0_f64), (OVERHEAD_MS, 375.0_f64)]);
    assert_eq!(response_timing_metrics(&anchored), expected);
}

#[test]
fn receive_anchored_without_a_window_inside_uses_the_provider_duration() {
    let recorded = windows("[[1002.0, 1003.0], [999.0, 1000.0], \"open\"]");
    let mut anchored = timing(1000.25_f64, 1001.0_f64);
    anchored.received_at = Some(1000.0_f64);
    anchored.llm_api_duration_ms = Some(400.0_f64);
    anchored.windows = Some(&recorded);
    let expected = metrics(&[(RESPONSE_MS, 1000.0_f64), (OVERHEAD_MS, 600.0_f64)]);
    assert_eq!(response_timing_metrics(&anchored), expected);
}

#[test]
fn start_anchored_window_ignores_the_windows_and_rounds_the_overhead() {
    let recorded = windows("[[1000.0, 1000.5]]");
    let mut started = timing(1000.0_f64, 1000.5_f64);
    started.llm_api_duration_ms = Some(123.456_78_f64);
    started.windows = Some(&recorded);
    let expected = metrics(&[(RESPONSE_MS, 500.0_f64), (OVERHEAD_MS, 376.5432_f64)]);
    assert_eq!(response_timing_metrics(&started), expected);
}

#[test]
fn cache_hit_takes_the_cache_read_unrounded_over_the_provider_duration() {
    let mut cached = timing(1000.0_f64, 1000.5_f64);
    cached.cache_read_ms = Some(0.123_456_f64);
    cached.llm_api_duration_ms = Some(100.0_f64);
    let overhead = 0.123_456_f64.mul_add(-1.0_f64, 500.0_f64);
    let expected = metrics(&[(RESPONSE_MS, 500.0_f64), (OVERHEAD_MS, overhead)]);
    assert_eq!(response_timing_metrics(&cached), expected);
}

#[test]
fn no_provider_duration_leaves_the_overhead_out() {
    let mut anchored = timing(1000.0_f64, 1000.5_f64);
    anchored.received_at = Some(999.5_f64);
    let expected = metrics(&[(RESPONSE_MS, 1000.0_f64)]);
    assert_eq!(response_timing_metrics(&anchored), expected);
}

#[rstest]
#[case::rounds_down(1.234_44_f64, 1.2344_f64)]
#[case::rounds_up(1.234_46_f64, 1.2345_f64)]
#[case::half_even(1.031_25_f64, 1.0312_f64)]
#[case::already_short(2.5_f64, 2.5_f64)]
fn overhead_rounds_to_four_places(#[case] provider_ms: f64, #[case] rounded: f64) {
    let mut started = timing(1000.0_f64, 1000.0_f64);
    started.llm_api_duration_ms = Some(provider_ms.mul_add(-1.0_f64, 0.0_f64));
    let answered = response_timing_metrics(&started);
    assert_eq!(answered.get(OVERHEAD_MS), Some(&rounded));
}

#[test]
fn detailed_keys_with_a_call_start_split_the_total() {
    let phases = PhaseTiming {
        llm_api_ms: 250.0_f64,
        window_start: 1000.0_f64,
        message_copy_ms: Some(0.123_456_f64),
        api_call_start: Some(1000.125_f64),
    };
    let mut hidden = HiddenParams::new();
    let timings = metrics(&[(RESPONSE_MS, 500.0_f64)]);
    stamp_response_metadata(&mut hidden, stamp(timings, Some(phases)));
    assert_eq!(hidden.get("timing_llm_api_ms"), Some(&number(250.0_f64)));
    assert_eq!(
        hidden.get("timing_message_copy_ms"),
        Some(&number(0.1235_f64))
    );
    assert_eq!(
        hidden.get("timing_pre_processing_ms"),
        Some(&number(125.0_f64))
    );
    assert_eq!(
        hidden.get("timing_post_processing_ms"),
        Some(&number(125.0_f64))
    );
}

#[test]
fn detailed_keys_without_a_call_start_skip_the_split() {
    let phases = PhaseTiming {
        llm_api_ms: 250.0_f64,
        window_start: 1000.0_f64,
        message_copy_ms: None,
        api_call_start: None,
    };
    let mut hidden = HiddenParams::new();
    let timings = metrics(&[(RESPONSE_MS, 500.0_f64)]);
    stamp_response_metadata(&mut hidden, stamp(timings, Some(phases)));
    assert_eq!(hidden.get("timing_llm_api_ms"), Some(&number(250.0_f64)));
    assert!(!hidden.contains_key("timing_message_copy_ms"));
    assert!(!hidden.contains_key("timing_pre_processing_ms"));
    assert!(!hidden.contains_key("timing_post_processing_ms"));
}

#[test]
fn detailed_post_processing_overrun_is_the_integer_zero() {
    let phases = PhaseTiming {
        llm_api_ms: 450.0_f64,
        window_start: 1000.0_f64,
        message_copy_ms: None,
        api_call_start: Some(1000.25_f64),
    };
    let mut hidden = HiddenParams::new();
    let timings = metrics(&[(RESPONSE_MS, 500.0_f64)]);
    stamp_response_metadata(&mut hidden, stamp(timings, Some(phases)));
    assert_eq!(
        hidden.get("timing_post_processing_ms"),
        Some(&Json::Number(Number::from(0_u8)))
    );
}

#[test]
fn stamp_keeps_present_keys_in_place_and_appends_in_litellm_order() {
    let mut hidden = HiddenParams::new();
    hidden.insert("model_id".to_owned(), Json::Text("deployment-1".to_owned()));
    hidden.insert(RESPONSE_MS.to_owned(), number(12.0_f64));
    hidden.insert("api_base".to_owned(), Json::Text("https://kept".to_owned()));
    let mut stamped = stamp(
        metrics(&[(RESPONSE_MS, 500.0_f64), (OVERHEAD_MS, 1.5_f64)]),
        None,
    );
    stamped.callback_duration_ms = 0.123_456_f64;
    stamped.response_cost = number(0.5_f64);
    stamped.additional_headers = Some(AdditionalHeaders::new());
    stamp_response_metadata(&mut hidden, stamped);
    let names: Vec<&str> = hidden.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        [
            "model_id",
            RESPONSE_MS,
            "api_base",
            OVERHEAD_MS,
            "callback_duration_ms",
            "litellm_call_id",
            "response_cost",
            "additional_headers",
            "litellm_model_name",
        ]
    );
    assert_eq!(hidden.get(RESPONSE_MS), Some(&number(500.0_f64)));
    assert_eq!(
        hidden.get("callback_duration_ms"),
        Some(&number(0.1235_f64))
    );
    assert_eq!(
        hidden.get("api_base"),
        Some(&Json::Text("https://kept".to_owned()))
    );
}

#[test]
fn stamp_writes_the_given_identity_and_a_missing_call_id_as_null() {
    let mut hidden = HiddenParams::new();
    let mut stamped = stamp(metrics(&[(RESPONSE_MS, 1.0_f64)]), None);
    stamped.call_id = None;
    stamped.model_name = None;
    stamped.api_base = Some(Json::Text("https://base".to_owned()));
    stamped.model_id = Some(Json::Null);
    stamp_response_metadata(&mut hidden, stamped);
    let names: Vec<&str> = hidden.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        [
            RESPONSE_MS,
            "callback_duration_ms",
            "litellm_call_id",
            "api_base",
            "model_id",
            "response_cost",
            "litellm_model_name",
        ]
    );
    assert_eq!(hidden.get("litellm_call_id"), Some(&Json::Null));
    assert_eq!(hidden.get("litellm_model_name"), Some(&Json::Null));
}

#[test]
fn reprocessed_headers_prefix_provider_headers_and_keep_the_internal_ones() {
    let hidden: HiddenParams = serde_json::from_str(
        r#"{"additional_headers":{"x-request-id":"req-1","x-litellm-model-group":"group-1","llm_provider-date":"today"}}"#,
    )
    .unwrap();
    let expected: AdditionalHeaders = serde_json::from_str(
        r#"{"x-litellm-model-group":"group-1","llm_provider-date":"today","llm_provider-x-request-id":"req-1"}"#,
    )
    .unwrap();
    assert_eq!(reprocessed_headers(&hidden), expected);
}

#[test]
fn reprocessed_headers_without_a_map_are_empty() {
    let hidden: HiddenParams = serde_json::from_str(r#"{"additional_headers":null}"#).unwrap();
    assert_eq!(reprocessed_headers(&hidden), AdditionalHeaders::new());
}
