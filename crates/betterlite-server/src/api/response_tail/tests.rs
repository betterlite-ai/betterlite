#![cfg(test)]

use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;
use rstest::rstest;

use super::{finish_body, header_cost, header_input};
use crate::custom_headers::input::KeyHeaderView;

fn object(text: &str) -> JsonMap {
    match serde_json::from_str::<JsonValue>(text).expect("the fixture parses") {
        JsonValue::Object(fields) => fields,
        other => panic!("the fixture is an object, got {other:?}"),
    }
}

fn key(region: Option<&str>) -> KeyHeaderView {
    KeyHeaderView {
        tpm_limit: None,
        rpm_limit: None,
        max_budget: None,
        spend: None,
        allowed_model_region: region.map(str::to_owned),
    }
}

#[test]
fn model_id_prefers_the_hidden_params() {
    let hidden = object(r#"{"model_id": "hidden-id"}"#);
    let data = object(r#"{"litellm_metadata": {"model_info": {"id": "data-id"}}}"#);
    let input = header_input(key(None), Some("call-1"), &hidden, &data, None);
    assert_eq!(input.model_id.as_deref(), Some("hidden-id"));
    assert_eq!(input.call_id.as_deref(), Some("call-1"));
}

#[test]
fn model_id_falls_back_to_the_request_metadata() {
    let data = object(r#"{"litellm_metadata": {"model_info": {"id": "data-id"}}}"#);
    let input = header_input(key(None), None, &JsonMap::new(), &data, None);
    assert_eq!(input.model_id.as_deref(), Some("data-id"));
}

#[rstest]
#[case::no_metadata("{}")]
#[case::metadata_without_model_info(r#"{"litellm_metadata": {}}"#)]
#[case::model_info_without_id(r#"{"litellm_metadata": {"model_info": {"id": null}}}"#)]
#[case::model_info_is_not_an_object(r#"{"litellm_metadata": {"model_info": 7}}"#)]
fn model_id_is_absent_when_nothing_names_it(#[case] data: &str) {
    let input = header_input(key(None), None, &JsonMap::new(), &object(data), None);
    assert_eq!(input.model_id, None);
}

#[test]
fn hidden_params_fill_the_shared_input() {
    let hidden = object(
        r#"{"cache_key": "cache-1", "api_base": "http://upstream", "fastest_response_batch_completion": true, "additional_headers": {"x-litellm-model-group": "messages-test"}}"#,
    );
    let data = object(r#"{"model": "messages-test"}"#);
    let input = header_input(
        key(Some("eu-west-1")),
        None,
        &hidden,
        &data,
        Some(JsonValue::Number(serde_json::Number::from(0_i64))),
    );
    assert_eq!(input.cache_key.as_deref(), Some("cache-1"));
    assert_eq!(input.api_base.as_deref(), Some("http://upstream"));
    assert_eq!(input.fastest_batch, Some(true));
    assert_eq!(input.model_region.as_deref(), Some("eu-west-1"));
    assert_eq!(
        input.extra,
        vec![(
            "x-litellm-model-group".to_owned(),
            JsonValue::String("messages-test".to_owned())
        )]
    );
    assert_eq!(input.request_data, data);
    assert!(input.logging.is_none());
}

fn cost(value: Option<JsonValue>) -> Option<f64> {
    value.and_then(|cost| cost.as_f64())
}

#[rstest]
#[case::hidden_cost_only("{}", r#"{"response_cost": 0.5}"#, Some(0.5))]
#[case::no_cost_at_all("{}", "{}", None)]
#[case::guardrail_only(
    r#"{"metadata": {"standard_logging_guardrail_information": [{"guardrail_cost": 0.25}]}}"#,
    "{}",
    Some(0.25)
)]
#[case::both_costs(
    r#"{"metadata": {"standard_logging_guardrail_information": [{"guardrail_cost": 0.25}]}}"#,
    r#"{"response_cost": 0.5}"#,
    Some(0.75)
)]
#[case::zero_guardrail_keeps_the_hidden_cost(
    r#"{"metadata": {"standard_logging_guardrail_information": [{"guardrail_cost": 0}]}}"#,
    r#"{"response_cost": 0.5}"#,
    Some(0.5)
)]
#[case::zero_guardrail_without_a_cost(
    r#"{"metadata": {"standard_logging_guardrail_information": []}}"#,
    "{}",
    None
)]
#[case::guardrail_in_the_litellm_metadata_bucket(
    r#"{"litellm_metadata": {"standard_logging_guardrail_information": [{"guardrail_cost": 0.25}]}}"#,
    "{}",
    Some(0.25)
)]
#[case::metadata_ignored_when_litellm_metadata_is_present(
    r#"{"metadata": {"standard_logging_guardrail_information": [{"guardrail_cost": 0.25}]}, "litellm_metadata": {}}"#,
    "{}",
    None
)]
#[case::litellm_metadata_is_not_a_mapping(
    r#"{"metadata": {"standard_logging_guardrail_information": [{"guardrail_cost": 0.25}]}, "litellm_metadata": "x"}"#,
    "{}",
    None
)]
#[case::malformed_guardrail_entry(
    r#"{"metadata": {"standard_logging_guardrail_information": {"guardrail_cost": 0.25}}}"#,
    r#"{"response_cost": 0.5}"#,
    Some(0.5)
)]
fn header_cost_adds_the_guardrail_cost(
    #[case] data: &str,
    #[case] hidden: &str,
    #[case] want: Option<f64>,
) {
    let computed_cost = header_cost(&object(hidden), &object(data));
    match (cost(&computed_cost), want) {
        (None, None) => {}
        (Some(got), Some(want)) => assert!((got - want).abs() < f64::EPSILON),
        (got, want) => panic!("expected {want:?}, got {got:?}"),
    }
}

#[test]
fn finish_body_always_removes_the_hidden_params() {
    let mut body = object(r#"{"type": "message", "_hidden_params": {"response_cost": 1}}"#);
    finish_body(&mut body, &object("{}"));
    assert!(!body.contains_key("_hidden_params"));
    assert!(!body.contains_key("guardrail_information"));
}

#[test]
fn finish_body_attaches_the_redacted_entries() {
    let data = object(
        r#"{"metadata": {"include_guardrail_response": true, "standard_logging_guardrail_information": [{"keyword": "secret", "snippet": "a secret", "match": "x", "regex": "y", "action": "BLOCK"}, "not-a-dict"]}}"#,
    );
    let mut body = object(r#"{"type": "message"}"#);
    finish_body(&mut body, &data);
    let entries = body
        .get("guardrail_information")
        .and_then(JsonValue::as_array)
        .expect("the entries are attached");
    assert_eq!(entries.len(), 1);
    let entry = entries.first().expect("one entry");
    assert_eq!(
        entry.get("action"),
        Some(&JsonValue::String("BLOCK".to_owned()))
    );
    assert_eq!(
        entry.get("keyword"),
        Some(&JsonValue::String("[REDACTED]".to_owned()))
    );
    assert_eq!(
        entry.get("snippet"),
        Some(&JsonValue::String("[REDACTED]".to_owned()))
    );
    assert_eq!(
        entry.get("match"),
        Some(&JsonValue::String("[REDACTED]".to_owned()))
    );
    assert_eq!(
        entry.get("regex"),
        Some(&JsonValue::String("[REDACTED]".to_owned()))
    );
}

#[test]
fn finish_body_reads_the_litellm_metadata_bucket() {
    let data = object(
        r#"{"litellm_metadata": {"include_guardrail_response": true, "standard_logging_guardrail_information": [{"match": "x"}]}}"#,
    );
    let mut body = object(r#"{"type": "message"}"#);
    finish_body(&mut body, &data);
    let entries = body
        .get("guardrail_information")
        .and_then(JsonValue::as_array)
        .expect("the entries are attached");
    assert_eq!(entries.len(), 1);
}

#[test]
fn finish_body_answers_an_empty_list_when_none_were_recorded() {
    let data = object(r#"{"metadata": {"include_guardrail_response": true}}"#);
    let mut body = object(r#"{"type": "message"}"#);
    finish_body(&mut body, &data);
    assert_eq!(
        body.get("guardrail_information"),
        Some(&JsonValue::Array(Vec::new()))
    );
}

#[rstest]
#[case::number(r#"{"metadata": {"include_guardrail_response": 1}}"#)]
#[case::text(r#"{"metadata": {"include_guardrail_response": "true"}}"#)]
#[case::null(r#"{"metadata": {"include_guardrail_response": null}}"#)]
#[case::false_flag(r#"{"metadata": {"include_guardrail_response": false}}"#)]
#[case::wrong_bucket_shape(r#"{"metadata": "include_guardrail_response: true"}"#)]
fn finish_body_needs_the_literal_true(#[case] data: &str) {
    let mut body = object(r#"{"type": "message"}"#);
    finish_body(&mut body, &object(data));
    assert!(!body.contains_key("guardrail_information"));
}

#[test]
fn finish_body_uses_the_first_bucket_with_a_list() {
    let data = object(
        r#"{"metadata": {"include_guardrail_response": true, "standard_logging_guardrail_information": [{"match": "first"}]}, "litellm_metadata": {"standard_logging_guardrail_information": []}}"#,
    );
    let mut body = object(r#"{"type": "message"}"#);
    finish_body(&mut body, &data);
    let entries = body
        .get("guardrail_information")
        .and_then(JsonValue::as_array)
        .expect("the entries are attached");
    assert_eq!(entries.len(), 1);
}
