#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_logging::fields::usage::Usage;
use betterlite_logging::passthrough_stream_logging::object::StreamLoggingObject;
use betterlite_logging::passthrough_stream_logging::types::HandlerOutcome;
use betterlite_models::cost_breakdown::CostBreakdown;
use betterlite_models::decisions::Json;
use rstest::rstest;
use rust_decimal::Decimal;
use tracing::Level;

mod support;

use super::DEFAULT_MODEL;
use super::VertexAiLiveLogger;
use super::cost;
use super::metadata;
use super::turns;
use super::usage;
use support::{
    FakeCost, Fixture, capture_logs, detail_count, field, frames, integer, kwargs, live_fixture,
    logging_object, number_text, result_json, text, timestamp,
};

const ONE_TURN: &str =
    r#"[{"usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":1,"totalTokenCount":4}}]"#;

const TWO_TURNS: &str = r#"[{"usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":1,"totalTokenCount":4}},
    {"usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":2,"totalTokenCount":7}}]"#;

fn recorded_usage(source: &str) -> Usage {
    usage::session_usage(&frames(source))
        .expect("the usage metadata is valid")
        .expect("the messages carry a usage snapshot")
}

fn stored_breakdown(logging_obj: &StreamLoggingObject) -> CostBreakdown {
    logging_obj
        .read(&mut |state| state.cost_breakdown.clone())
        .expect("the logging state is present")
        .expect("a stored cost breakdown")
}

fn run(fixture: &Fixture, recorder: &Arc<FakeCost>) -> HandlerOutcome {
    let logger = VertexAiLiveLogger::new(Arc::clone(recorder));
    logger.vertex_ai_live_passthrough_handler(support::input(fixture))
}

#[test]
fn usage_sums_every_usage_metadata_snapshot() {
    let found = recorded_usage(
        r#"[{"usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":1,"totalTokenCount":4}},
            {"serverContent":{"modelTurn":{"parts":[]}}},
            {"usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":2,"totalTokenCount":7}}]"#,
    );
    assert_eq!(found.prompt_tokens, 8);
    assert_eq!(found.completion_tokens, 3);
    assert_eq!(found.total_tokens, 11);
}

#[test]
fn usage_skips_frames_that_are_not_usage_objects() {
    let found = recorded_usage(
        r#"[5,"text",{"usageMetadata":5},{"usageMetadata":null},{"usageMetadata":[1]},
            {"usageMetadata":{"promptTokenCount":2}}]"#,
    );
    assert_eq!(found.prompt_tokens, 2);
    assert_eq!(found.completion_tokens, 0);
    assert_eq!(found.total_tokens, 2);
}

#[test]
fn usage_absent_counts_are_zero() {
    let found = recorded_usage(r#"[{"usageMetadata":{}}]"#);
    assert_eq!(found.prompt_tokens, 0);
    assert_eq!(found.completion_tokens, 0);
    assert_eq!(found.total_tokens, 0);
    assert_eq!(
        detail_count(found.prompt_tokens_details.as_ref(), "text_tokens"),
        None
    );
}

#[test]
fn usage_without_a_usage_metadata_frame_is_none() {
    let found = usage::session_usage(&frames(r#"[{"serverContent":{}},5]"#))
        .expect("the frames hold no invalid count");
    assert!(found.is_none());
}

#[rstest]
#[case::text(r#""ten""#)]
#[case::null("null")]
#[case::float("1.5")]
#[case::boolean("true")]
fn usage_a_non_integer_count_is_an_error(#[case] value: &str) {
    let source = format!(r#"[{{"usageMetadata":{{"promptTokenCount":{value}}}}}]"#);
    let error = usage::session_usage(&frames(&source)).expect_err("a bad count is an error");
    assert_eq!(
        error.to_string(),
        "the promptTokenCount token count is not an integer"
    );
}

#[test]
fn usage_a_lone_unpriced_detail_takes_its_own_snapshots_residual() {
    let found = recorded_usage(
        r#"[{"usageMetadata":{"promptTokenCount":10,"promptTokensDetails":[
              {"modality":"TEXT","tokenCount":6},{"modality":"AUDIO"}]}},
            {"usageMetadata":{"promptTokenCount":3,"promptTokensDetails":[
              {"modality":"TEXT","tokenCount":6},{"modality":"AUDIO"}]}}]"#,
    );
    assert_eq!(found.prompt_tokens, 13);
    assert_eq!(
        detail_count(found.prompt_tokens_details.as_ref(), "text_tokens"),
        Some(12)
    );
    assert_eq!(
        detail_count(found.prompt_tokens_details.as_ref(), "audio_tokens"),
        Some(4)
    );
    assert_eq!(found.total_tokens, 13);
}

#[test]
fn usage_two_unpriced_details_take_no_residual() {
    let found = recorded_usage(
        r#"[{"usageMetadata":{"promptTokenCount":10,"promptTokensDetails":[
              {"modality":"TEXT","tokenCount":6},{"modality":"AUDIO"},{"modality":"IMAGE"}]}}]"#,
    );
    assert_eq!(found.prompt_tokens, 10);
    assert_eq!(
        detail_count(found.prompt_tokens_details.as_ref(), "text_tokens"),
        Some(6)
    );
    assert_eq!(
        detail_count(found.prompt_tokens_details.as_ref(), "audio_tokens"),
        None
    );
    assert_eq!(
        detail_count(found.prompt_tokens_details.as_ref(), "image_tokens"),
        None
    );
}

#[test]
fn usage_a_detail_with_a_non_integer_token_count_takes_the_residual() {
    let found = recorded_usage(
        r#"[{"usageMetadata":{"promptTokenCount":5,"promptTokensDetails":[
              {"modality":"AUDIO","tokenCount":"2"}]}}]"#,
    );
    assert_eq!(
        detail_count(found.prompt_tokens_details.as_ref(), "audio_tokens"),
        Some(5)
    );
}

#[test]
fn usage_detail_entries_that_are_not_objects_are_skipped() {
    let found = recorded_usage(
        r#"[{"usageMetadata":{"promptTokenCount":4,"promptTokensDetails":[5,"x",{"tokenCount":4}]}}]"#,
    );
    assert_eq!(
        detail_count(found.prompt_tokens_details.as_ref(), "text_tokens"),
        Some(4)
    );
}

#[test]
fn usage_modality_totals_keep_first_appearance_order_and_drop_zeros() {
    let totals = metadata::aggregate(&frames(
        r#"[{"usageMetadata":{"promptTokenCount":5,"promptTokensDetails":[
              {"modality":"AUDIO","tokenCount":2},{"modality":"TEXT","tokenCount":3},
              {"modality":"IMAGE","tokenCount":0}]}}]"#,
    ))
    .expect("the usage metadata is valid")
    .expect("the messages carry a snapshot");
    let modalities: Vec<(&str, i64)> = totals
        .prompt_modalities
        .iter()
        .map(|(name, count)| (name.as_str(), *count))
        .collect();
    assert_eq!(modalities, vec![("AUDIO", 2), ("TEXT", 3)]);
}

#[test]
fn usage_a_non_string_modality_is_an_error() {
    let error = usage::session_usage(&frames(
        r#"[{"usageMetadata":{"promptTokensDetails":[{"modality":5,"tokenCount":1}]}}]"#,
    ))
    .expect_err("a bad modality is an error");
    assert_eq!(
        error.to_string(),
        "the promptTokensDetails modality is not a string"
    );
}

#[test]
fn usage_known_modalities_map_to_their_details_keys() {
    let found = recorded_usage(
        r#"[{"usageMetadata":{"promptTokenCount":21,"promptTokensDetails":[
              {"modality":"VIDEO","tokenCount":4},{"modality":"DOCUMENT","tokenCount":5},
              {"modality":"TEXT","tokenCount":1},{"modality":"IMAGE","tokenCount":3},
              {"modality":"AUDIO","tokenCount":2},{"modality":"text","tokenCount":6}]}}]"#,
    );
    assert_eq!(found.prompt_tokens, 21);
    assert_eq!(
        detail_count(found.prompt_tokens_details.as_ref(), "text_tokens"),
        Some(1)
    );
    assert_eq!(
        detail_count(found.prompt_tokens_details.as_ref(), "audio_tokens"),
        Some(2)
    );
    assert_eq!(
        detail_count(found.prompt_tokens_details.as_ref(), "image_tokens"),
        Some(3)
    );
    assert_eq!(
        detail_count(found.prompt_tokens_details.as_ref(), "video_tokens"),
        Some(4)
    );
    let details = found
        .prompt_tokens_details
        .as_ref()
        .expect("prompt details");
    assert!(!details.contains_key("document_tokens"));
}

#[test]
fn usage_zero_declared_counts_fall_back_to_the_modality_sums() {
    let found = recorded_usage(
        r#"[{"usageMetadata":{
              "promptTokensDetails":[
                {"modality":"TEXT","tokenCount":1},{"modality":"AUDIO","tokenCount":2},
                {"modality":"IMAGE","tokenCount":3},{"modality":"VIDEO","tokenCount":4},
                {"modality":"DOCUMENT","tokenCount":5},{"modality":"text","tokenCount":6}],
              "candidatesTokensDetails":[{"modality":"TEXT","tokenCount":7}]}}]"#,
    );
    assert_eq!(found.prompt_tokens, 21);
    assert_eq!(found.completion_tokens, 7);
    assert_eq!(found.total_tokens, 28);
}

#[test]
fn usage_a_tool_use_count_goes_into_the_prompt_details() {
    let found =
        recorded_usage(r#"[{"usageMetadata":{"promptTokenCount":3,"toolUsePromptTokenCount":4}}]"#);
    assert_eq!(
        detail_count(found.prompt_tokens_details.as_ref(), "tool_use_tokens"),
        Some(4)
    );
}

#[test]
fn usage_an_absent_tool_use_count_leaves_the_detail_out() {
    let found = recorded_usage(r#"[{"usageMetadata":{"promptTokenCount":3}}]"#);
    assert_eq!(
        detail_count(found.prompt_tokens_details.as_ref(), "tool_use_tokens"),
        None
    );
}

#[test]
fn usage_candidate_modalities_fill_the_completion_details() {
    let found = recorded_usage(
        r#"[{"usageMetadata":{"candidatesTokenCount":7,"candidatesTokensDetails":[
              {"modality":"TEXT","tokenCount":7}]}}]"#,
    );
    assert_eq!(found.completion_tokens, 7);
    assert_eq!(
        detail_count(found.completion_tokens_details.as_ref(), "text_tokens"),
        Some(7)
    );
}

#[test]
fn usage_an_overflowing_prompt_sum_is_an_error() {
    let source = format!(
        r#"[{{"usageMetadata":{{"promptTokenCount":{}}}}},{{"usageMetadata":{{"promptTokenCount":1}}}}]"#,
        i64::MAX
    );
    let error = usage::session_usage(&frames(&source)).expect_err("an overflow is an error");
    assert_eq!(
        error.to_string(),
        "the promptTokenCount token counts overflow"
    );
}

#[test]
fn turn_a_turn_ends_at_each_usage_metadata_frame() {
    let messages = frames(
        r#"[{"serverContent":{}},{"usageMetadata":{"promptTokenCount":1}},
            {"serverContent":{}},{"serverContent":{}},{"usageMetadata":{"promptTokenCount":2}},
            {"serverContent":{}}]"#,
    );
    let split = turns::turns(&messages);
    assert_eq!(split.len(), 2);
    assert_eq!(split[0].len(), 2);
    assert_eq!(split[1].len(), 3);
}

#[test]
fn turn_grounding_counts_the_same_query_once_per_turn() {
    let found = recorded_usage(
        r#"[{"serverContent":{"groundingMetadata":{"webSearchQueries":["cats"]}}},
            {"usageMetadata":{"promptTokenCount":1}},
            {"serverContent":{"groundingMetadata":{"webSearchQueries":["cats"]}}},
            {"usageMetadata":{"promptTokenCount":1}}]"#,
    );
    assert_eq!(
        detail_count(found.prompt_tokens_details.as_ref(), "web_search_requests"),
        Some(2)
    );
}

#[test]
fn turn_grounding_after_the_last_usage_frame_is_ignored() {
    let found = recorded_usage(
        r#"[{"usageMetadata":{"promptTokenCount":1}},
            {"serverContent":{"groundingMetadata":{"webSearchQueries":["cats"]}}}]"#,
    );
    assert_eq!(
        detail_count(found.prompt_tokens_details.as_ref(), "web_search_requests"),
        None
    );
}

#[test]
fn turn_grounding_before_its_usage_frame_counts() {
    let found = recorded_usage(
        r#"[{"serverContent":{"groundingMetadata":{"webSearchQueries":["cats","dogs"]}}},
            {"usageMetadata":{"promptTokenCount":1}}]"#,
    );
    assert_eq!(
        detail_count(found.prompt_tokens_details.as_ref(), "web_search_requests"),
        Some(2)
    );
}

#[test]
fn turn_grounding_sums_maps_requests_across_turns() {
    let found = recorded_usage(
        r#"[{"serverContent":{"groundingMetadata":{"groundingChunks":[{"maps":{}}]}}},
            {"usageMetadata":{"promptTokenCount":1}},
            {"serverContent":{"groundingMetadata":{"groundingChunks":[{"maps":{}}]}}},
            {"usageMetadata":{"promptTokenCount":1}}]"#,
    );
    assert_eq!(
        detail_count(
            found.prompt_tokens_details.as_ref(),
            "google_maps_grounding_requests"
        ),
        Some(2)
    );
}

#[test]
fn turn_grounding_without_queries_is_absent() {
    let found = recorded_usage(
        r#"[{"serverContent":{"groundingMetadata":{}}},
            {"usageMetadata":{"promptTokenCount":1}}]"#,
    );
    assert_eq!(
        detail_count(found.prompt_tokens_details.as_ref(), "web_search_requests"),
        None
    );
    assert_eq!(
        detail_count(
            found.prompt_tokens_details.as_ref(),
            "google_maps_grounding_requests"
        ),
        None
    );
}

#[test]
fn turn_grounding_metadata_that_is_not_an_object_is_skipped() {
    let found = recorded_usage(
        r#"[{"serverContent":{"groundingMetadata":5}},{"serverContent":5},5,
            {"usageMetadata":{"promptTokenCount":1}}]"#,
    );
    assert_eq!(
        detail_count(found.prompt_tokens_details.as_ref(), "web_search_requests"),
        None
    );
}

#[test]
fn cost_prices_each_turn_on_its_own_usage() {
    let fixture = live_fixture(TWO_TURNS);
    let recorder = FakeCost::priced(&[Decimal::new(25, 2), Decimal::new(50, 2)]);
    let found = cost::session_cost(
        &fixture.messages,
        "gemini-x",
        &fixture.logging_obj,
        recorder.as_ref(),
    )
    .expect("a valid session cost");
    assert_eq!(found, Some(Decimal::new(75, 2)));
    let calls = recorder.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].model.as_deref(), Some("gemini-x"));
    assert_eq!(calls[0].prompt_tokens, 3);
    assert_eq!(calls[0].completion_tokens, 1);
    assert_eq!(calls[1].prompt_tokens, 5);
    assert_eq!(calls[1].completion_tokens, 2);
}

#[test]
fn cost_each_turn_is_priced_with_its_own_grounding() {
    let fixture = live_fixture(
        r#"[{"serverContent":{"groundingMetadata":{"webSearchQueries":["cats"]}}},
            {"usageMetadata":{"promptTokenCount":1}},
            {"usageMetadata":{"promptTokenCount":1}}]"#,
    );
    let recorder = FakeCost::priced(&[Decimal::new(25, 2), Decimal::new(25, 2)]);
    let found = cost::session_cost(
        &fixture.messages,
        "gemini-x",
        &fixture.logging_obj,
        recorder.as_ref(),
    )
    .expect("a valid session cost");
    assert_eq!(found, Some(Decimal::new(50, 2)));
    let calls = recorder.calls();
    assert_eq!(calls[0].web_search_requests, Some(1));
    assert_eq!(calls[1].web_search_requests, None);
}

#[test]
fn cost_the_session_total_subtracts_the_repeated_fixed_margin() {
    let fixture = live_fixture(TWO_TURNS);
    let first = margin_only_breakdown();
    let recorder = FakeCost::new(vec![
        (Some(Decimal::new(31, 1)), Some(first.clone())),
        (Some(Decimal::new(31, 1)), Some(first)),
    ]);
    let found = cost::session_cost(
        &fixture.messages,
        "gemini-x",
        &fixture.logging_obj,
        recorder.as_ref(),
    )
    .expect("a valid session cost");
    assert_eq!(found, Some(Decimal::new(61, 1)));
    let stored = stored_breakdown(&fixture.logging_obj);
    assert_eq!(stored.input_cost, Some(Decimal::new(20, 1)));
    assert_eq!(stored.output_cost, Some(Decimal::new(40, 1)));
    assert_eq!(stored.tool_usage_cost, Some(Decimal::ZERO));
    assert_eq!(stored.total_cost, Some(Decimal::new(61, 1)));
    assert_eq!(stored.margin_fixed_amount, Some(Decimal::new(1, 1)));
    assert_eq!(stored.margin_total_amount, Some(Decimal::new(1, 1)));
    assert_eq!(stored.additional_costs, None);
}

fn margin_only_breakdown() -> CostBreakdown {
    CostBreakdown {
        service_tier: None,
        data_residency: None,
        vertex_location: None,
        input_cost: Some(Decimal::new(10, 1)),
        cache_read_cost: None,
        cache_creation_cost: None,
        output_cost: Some(Decimal::new(20, 1)),
        reasoning_cost: None,
        total_cost: Some(Decimal::new(31, 1)),
        tool_usage_cost: None,
        guardrail_cost: None,
        additional_costs: None,
        original_cost: None,
        discount_percent: None,
        discount_amount: None,
        margin_percent: None,
        margin_fixed_amount: Some(Decimal::new(1, 1)),
        margin_total_amount: Some(Decimal::new(1, 1)),
        extra: BTreeMap::new(),
    }
}

fn first_turn_breakdown() -> CostBreakdown {
    CostBreakdown {
        service_tier: Some("priority".to_owned()),
        data_residency: Some("eu".to_owned()),
        vertex_location: Some("us-east5".to_owned()),
        input_cost: Some(Decimal::new(10, 1)),
        cache_read_cost: Some(Decimal::new(2, 1)),
        cache_creation_cost: Some(Decimal::new(3, 1)),
        output_cost: Some(Decimal::new(20, 1)),
        reasoning_cost: Some(Decimal::new(4, 1)),
        total_cost: Some(Decimal::new(39, 1)),
        tool_usage_cost: Some(Decimal::new(5, 1)),
        guardrail_cost: None,
        additional_costs: None,
        original_cost: Some(Decimal::new(40, 1)),
        discount_percent: Some(Decimal::new(5, 0)),
        discount_amount: Some(Decimal::new(1, 1)),
        margin_percent: Some(Decimal::new(10, 0)),
        margin_fixed_amount: Some(Decimal::new(1, 1)),
        margin_total_amount: Some(Decimal::new(1, 1)),
        extra: BTreeMap::new(),
    }
}

fn second_turn_breakdown() -> CostBreakdown {
    CostBreakdown {
        service_tier: Some("standard".to_owned()),
        data_residency: None,
        vertex_location: None,
        input_cost: Some(Decimal::new(20, 1)),
        cache_read_cost: Some(Decimal::new(1, 1)),
        cache_creation_cost: Some(Decimal::ZERO),
        output_cost: Some(Decimal::new(10, 1)),
        reasoning_cost: Some(Decimal::ZERO),
        total_cost: None,
        tool_usage_cost: Some(Decimal::new(3, 1)),
        guardrail_cost: None,
        additional_costs: None,
        original_cost: Some(Decimal::new(10, 1)),
        discount_percent: Some(Decimal::new(99, 0)),
        discount_amount: Some(Decimal::new(2, 1)),
        margin_percent: Some(Decimal::new(99, 0)),
        margin_fixed_amount: Some(Decimal::new(1, 1)),
        margin_total_amount: Some(Decimal::new(1, 1)),
        extra: BTreeMap::new(),
    }
}

fn merged_recorder() -> Arc<FakeCost> {
    FakeCost::new(vec![
        (Some(Decimal::new(1, 0)), Some(first_turn_breakdown())),
        (Some(Decimal::new(2, 0)), Some(second_turn_breakdown())),
    ])
}

#[test]
fn cost_the_merged_breakdown_sums_the_cost_fields() {
    let fixture = live_fixture(TWO_TURNS);
    let recorder = merged_recorder();
    let found = cost::session_cost(
        &fixture.messages,
        "gemini-x",
        &fixture.logging_obj,
        recorder.as_ref(),
    )
    .expect("a valid session cost");
    assert_eq!(found, Some(Decimal::new(29, 1)));
    let stored = stored_breakdown(&fixture.logging_obj);
    assert_eq!(stored.input_cost, Some(Decimal::new(30, 1)));
    assert_eq!(stored.output_cost, Some(Decimal::new(30, 1)));
    assert_eq!(stored.tool_usage_cost, Some(Decimal::new(8, 1)));
    assert_eq!(stored.cache_read_cost, Some(Decimal::new(3, 1)));
    assert_eq!(stored.cache_creation_cost, Some(Decimal::new(3, 1)));
    assert_eq!(stored.reasoning_cost, Some(Decimal::new(4, 1)));
    assert_eq!(stored.original_cost, Some(Decimal::new(50, 1)));
    assert_eq!(stored.discount_amount, Some(Decimal::new(3, 1)));
    assert_eq!(stored.total_cost, Some(Decimal::new(29, 1)));
}

#[test]
fn cost_the_merged_breakdown_keeps_the_first_turns_labels() {
    let fixture = live_fixture(TWO_TURNS);
    let recorder = merged_recorder();
    cost::session_cost(
        &fixture.messages,
        "gemini-x",
        &fixture.logging_obj,
        recorder.as_ref(),
    )
    .expect("a valid session cost");
    let stored = stored_breakdown(&fixture.logging_obj);
    assert_eq!(stored.service_tier.as_deref(), Some("priority"));
    assert_eq!(stored.data_residency.as_deref(), Some("eu"));
    assert_eq!(stored.vertex_location.as_deref(), Some("us-east5"));
    assert_eq!(stored.discount_percent, Some(Decimal::new(5, 0)));
    assert_eq!(stored.margin_percent, Some(Decimal::new(10, 0)));
    assert_eq!(stored.margin_fixed_amount, Some(Decimal::new(1, 1)));
    assert_eq!(stored.margin_total_amount, Some(Decimal::new(1, 1)));
    assert_eq!(stored.additional_costs, None);
}

#[test]
fn cost_an_unpriced_turn_makes_the_session_cost_none() {
    let fixture = live_fixture(TWO_TURNS);
    let first = CostBreakdown {
        service_tier: None,
        data_residency: None,
        vertex_location: None,
        input_cost: Some(Decimal::new(10, 1)),
        cache_read_cost: None,
        cache_creation_cost: None,
        output_cost: None,
        reasoning_cost: None,
        total_cost: None,
        tool_usage_cost: None,
        guardrail_cost: None,
        additional_costs: None,
        original_cost: None,
        discount_percent: None,
        discount_amount: None,
        margin_percent: None,
        margin_fixed_amount: None,
        margin_total_amount: None,
        extra: BTreeMap::new(),
    };
    let recorder = FakeCost::new(vec![(Some(Decimal::new(1, 0)), Some(first)), (None, None)]);
    let found = cost::session_cost(
        &fixture.messages,
        "gemini-x",
        &fixture.logging_obj,
        recorder.as_ref(),
    )
    .expect("a valid session cost");
    assert!(found.is_none());
    assert_eq!(recorder.calls().len(), 2);
    assert_eq!(
        stored_breakdown(&fixture.logging_obj).input_cost,
        Some(Decimal::new(10, 1))
    );
}

#[test]
fn cost_an_unpriced_first_turn_still_prices_every_turn() {
    let fixture = live_fixture(TWO_TURNS);
    let recorder = FakeCost::new(vec![
        (None, None),
        (Some(Decimal::new(2, 0)), Some(CostBreakdown::default())),
    ]);
    let found = cost::session_cost(
        &fixture.messages,
        "gemini-x",
        &fixture.logging_obj,
        recorder.as_ref(),
    )
    .expect("a valid session cost");
    assert!(found.is_none());
    assert_eq!(recorder.calls().len(), 2);
}

#[test]
fn cost_a_priced_turn_without_a_breakdown_makes_the_session_cost_none() {
    let fixture = live_fixture(ONE_TURN);
    let recorder = FakeCost::new(vec![(Some(Decimal::new(1, 0)), None)]);
    let found = cost::session_cost(
        &fixture.messages,
        "gemini-x",
        &fixture.logging_obj,
        recorder.as_ref(),
    )
    .expect("a valid session cost");
    assert!(found.is_none());
    assert_eq!(recorder.calls().len(), 1);
}

#[test]
fn cost_a_session_without_turns_calls_no_recorder() {
    let recorder = FakeCost::unpriced();
    let logging = logging_object();
    let messages = frames(r#"[{"serverContent":{}}]"#);
    let found = cost::session_cost(&messages, "gemini-x", &logging, recorder.as_ref())
        .expect("a valid session cost");
    assert!(found.is_none());
    assert!(recorder.calls().is_empty());
}

#[test]
fn handler_uses_the_default_model_and_provider() {
    let fixture = live_fixture(ONE_TURN);
    let recorder = FakeCost::unpriced();
    let outcome = run(&fixture, &recorder);
    let response = result_json(&outcome);
    assert_eq!(text(&response, "model"), DEFAULT_MODEL);
    assert_eq!(text(&response, "object"), "chat.completion");
    assert_eq!(
        outcome.kwargs.entries.get("model").cloned(),
        Some(Json::Text(DEFAULT_MODEL.to_owned()))
    );
    assert_eq!(
        outcome.kwargs.entries.get("custom_llm_provider").cloned(),
        Some(Json::Text("vertex_ai".to_owned()))
    );
    let calls = recorder.calls();
    assert_eq!(calls[0].model.as_deref(), Some(DEFAULT_MODEL));
}

#[test]
fn handler_keeps_an_explicit_model_and_a_null_provider() {
    let mut fixture = live_fixture(ONE_TURN);
    fixture.kwargs = kwargs(&[
        ("model", Json::Text(String::new())),
        ("custom_llm_provider", Json::Null),
    ]);
    let outcome = run(&fixture, &FakeCost::unpriced());
    assert_eq!(text(&result_json(&outcome), "model"), "");
    assert_eq!(
        outcome.kwargs.entries.get("custom_llm_provider").cloned(),
        Some(Json::Null)
    );
}

#[test]
fn handler_writes_the_model_and_provider_and_keeps_the_callers_keys() {
    let mut fixture = live_fixture(ONE_TURN);
    fixture.kwargs = kwargs(&[
        ("request_id", Json::Text("r1".to_owned())),
        ("model", Json::Text("gemini-1.5-live".to_owned())),
        ("custom_llm_provider", Json::Text("vertex_ai".to_owned())),
    ]);
    let outcome = run(&fixture, &FakeCost::unpriced());
    assert_eq!(
        outcome.kwargs.entries.get("request_id").cloned(),
        Some(Json::Text("r1".to_owned()))
    );
    assert_eq!(
        outcome.kwargs.entries.get("model").cloned(),
        Some(Json::Text("gemini-1.5-live".to_owned()))
    );
    assert_eq!(
        outcome.kwargs.entries.get("custom_llm_provider").cloned(),
        Some(Json::Text("vertex_ai".to_owned()))
    );
}

#[test]
fn handler_logs_the_model_and_provider() {
    let (logs, _guard) = capture_logs(Level::DEBUG);
    let fixture = live_fixture(ONE_TURN);
    let outcome = run(&fixture, &FakeCost::unpriced());
    assert!(outcome.result.is_some());
    assert!(logs.contents().contains(&format!(
        "Vertex AI Live API model: {DEFAULT_MODEL}, custom_llm_provider: vertex_ai"
    )));
}

#[test]
fn handler_without_usage_logs_a_warning() {
    let (logs, _guard) = capture_logs(Level::WARN);
    let fixture = live_fixture(r#"[{"serverContent":{}}]"#);
    let outcome = run(&fixture, &FakeCost::unpriced());
    assert!(outcome.result.is_none());
    assert!(
        logs.contents()
            .contains("No usage metadata found in Vertex AI Live API WebSocket messages")
    );
}

#[test]
fn handler_without_usage_returns_no_result_and_the_input_kwargs() {
    let mut fixture = live_fixture(r#"[{"serverContent":{}}]"#);
    fixture.kwargs = kwargs(&[("request_id", Json::Text("r1".to_owned()))]);
    let outcome = run(&fixture, &FakeCost::unpriced());
    assert!(outcome.result.is_none());
    assert_eq!(outcome.kwargs, fixture.kwargs);
}

#[test]
fn handler_an_invalid_count_returns_no_result_and_the_input_kwargs() {
    let (buffer, _guard) = capture_logs(Level::ERROR);
    let mut fixture = live_fixture(r#"[{"usageMetadata":{"promptTokenCount":"ten"}}]"#);
    fixture.kwargs = kwargs(&[("request_id", Json::Text("r1".to_owned()))]);
    let recorder = FakeCost::unpriced();
    let outcome = run(&fixture, &recorder);
    assert!(outcome.result.is_none());
    assert_eq!(outcome.kwargs, fixture.kwargs);
    assert!(recorder.calls().is_empty());
    let logs = buffer.contents();
    assert!(logs.contains("Error in Vertex AI Live API passthrough handler:"));
    assert!(logs.contains("the promptTokenCount token count is not an integer"));
}

#[test]
fn handler_the_response_carries_the_session_usage() {
    let fixture = live_fixture(
        r#"[{"usageMetadata":{"promptTokenCount":7,"candidatesTokenCount":2,"totalTokenCount":9,
             "promptTokensDetails":[{"modality":"TEXT","tokenCount":7}],
             "candidatesTokensDetails":[{"modality":"TEXT","tokenCount":2}]}}]"#,
    );
    let outcome = run(&fixture, &FakeCost::unpriced());
    let response = result_json(&outcome);
    let usage = field(&response, "usage");
    assert_eq!(integer(usage, "prompt_tokens"), 7);
    assert_eq!(integer(usage, "completion_tokens"), 2);
    assert_eq!(integer(usage, "total_tokens"), 9);
    assert_eq!(
        integer(&field(usage, "prompt_tokens_details"), "text_tokens"),
        7
    );
    assert_eq!(
        integer(&field(usage, "completion_tokens_details"), "text_tokens"),
        2
    );
    assert_eq!(field(&response, "choices"), &Json::List(Vec::new()));
    let Json::Object(fields) = &response else {
        panic!("the stand-in response is an object");
    };
    assert!(!fields.contains_key("_hidden_params"));
}

#[rstest]
#[case::whole_second(
    "2024-01-01T00:00:00+00:00",
    "vertex-ai-live-1704067200.0",
    1_704_067_200
)]
#[case::microseconds(
    "2024-01-01T00:00:00.123456+00:00",
    "vertex-ai-live-1704067200.123456",
    1_704_067_200
)]
#[case::milliseconds(
    "2024-01-01T00:00:00.500+00:00",
    "vertex-ai-live-1704067200.5",
    1_704_067_200
)]
#[case::before_the_epoch("1969-12-31T23:59:59.500000+00:00", "vertex-ai-live--0.5", 0)]
#[case::before_the_epoch_whole_second("1969-12-31T23:59:59+00:00", "vertex-ai-live--1.0", -1)]
#[case::at_the_epoch("1970-01-01T00:00:00.500000+00:00", "vertex-ai-live-0.5", 0)]
fn handler_the_id_and_created_come_from_the_start_time(
    #[case] start: &str,
    #[case] id: &str,
    #[case] created: i64,
) {
    let mut fixture = live_fixture(ONE_TURN);
    fixture.start_time = timestamp(start);
    let outcome = run(&fixture, &FakeCost::unpriced());
    let response = result_json(&outcome);
    assert_eq!(text(&response, "id"), id);
    assert_eq!(integer(&response, "created"), created);
}

#[test]
fn handler_the_response_carries_the_hidden_session_cost() {
    let fixture = live_fixture(ONE_TURN);
    let recorder = FakeCost::priced(&[Decimal::new(25, 2)]);
    let outcome = run(&fixture, &recorder);
    let response = result_json(&outcome);
    let hidden = field(&response, "_hidden_params");
    assert_eq!(number_text(field(hidden, "response_cost")), "0.25");
}

#[rstest]
#[case::unsafe_model("gemini live", "[REDACTED]")]
#[case::safe_model("gemini-2.0-flash:live", "gemini-2.0-flash:live")]
fn handler_the_cost_log_redacts_an_unsafe_model(#[case] model: &str, #[case] logged: &str) {
    let (logs, _guard) = capture_logs(Level::DEBUG);
    let mut fixture = live_fixture(ONE_TURN);
    fixture.kwargs = kwargs(&[("model", Json::Text(model.to_owned()))]);
    let outcome = run(&fixture, &FakeCost::priced(&[Decimal::new(1, 0)]));
    assert!(outcome.result.is_some());
    assert!(logs.contents().contains(&format!("Model: {logged}")));
}
