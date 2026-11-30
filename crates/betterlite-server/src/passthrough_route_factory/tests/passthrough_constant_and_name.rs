use betterlite_models::decisions::Json;

use super::super::failure;
use super::super::state::{PassThroughState, set_passthrough_state, take_passthrough_state};
use super::support;
use crate::passthrough::{
    CUSTOM_BODY_STATE_KEY, ENDPOINT_MARKER, MODEL_INFO_STATE_KEY, RAW_BODY_STATE_KEY,
};

#[test]
fn the_state_key_constants_match_litellm() {
    assert_eq!(CUSTOM_BODY_STATE_KEY, "litellm_pass_through_custom_body");
    assert_eq!(RAW_BODY_STATE_KEY, "litellm_pass_through_raw_body");
    assert_eq!(
        MODEL_INFO_STATE_KEY,
        "litellm_pass_through_deployment_model_info"
    );
}

#[test]
fn the_endpoint_marker_constant_matches_litellm() {
    assert_eq!(ENDPOINT_MARKER, "__litellm_pass_through_endpoint__");
}

#[test]
fn the_call_id_names_match_litellm() {
    assert_eq!(failure::CALL_ID_HEADER, "x-litellm-call-id");
    assert_eq!(failure::CALL_ID_FIELD, "litellm_call_id");
}

#[test]
fn the_openai_error_types_follow_the_status_mapping() {
    assert_eq!(failure::openai_error_type_for(401), "authentication_error");
    assert_eq!(failure::openai_error_type_for(403), "permission_error");
    assert_eq!(failure::openai_error_type_for(429), "rate_limit_error");
    assert_eq!(failure::openai_error_type_for(400), "invalid_request_error");
    assert_eq!(failure::openai_error_type_for(404), "invalid_request_error");
    assert_eq!(failure::openai_error_type_for(500), "internal_server_error");
    assert_eq!(failure::openai_error_type_for(503), "internal_server_error");
}

#[test]
fn the_state_helpers_round_trip_the_typed_value() {
    let mut extensions = axum::http::Extensions::new();
    set_passthrough_state(
        &mut extensions,
        PassThroughState {
            custom_body: Some(support::json_map(r#"{"a": 1}"#)),
            raw_body: None,
            deployment_model_info: None,
        },
    );
    let taken = take_passthrough_state(&mut extensions).unwrap();
    assert_eq!(taken.custom_body, Some(support::json_map(r#"{"a": 1}"#)));
    assert!(taken.raw_body.is_none());
    assert!(taken.deployment_model_info.is_none());
}

#[tokio::test]
async fn the_guardrails_argument_reaches_the_relay_as_guardrails_config() {
    let scripted = support::scripted();
    let mut params = support::params(support::TARGET);
    params.guardrails = Some(Json::Text("route-guardrail".to_owned()));
    let endpoint = support::url_endpoint(&scripted, params);
    let mut request = support::request("{}");
    support::call_default(&endpoint, &mut request)
        .await
        .unwrap();
    assert_eq!(
        support::first_relay_args(&scripted).guardrails_config,
        Some(Json::Text("route-guardrail".to_owned()))
    );
}

#[tokio::test]
async fn the_default_query_params_argument_reaches_the_relay() {
    let scripted = support::scripted();
    let mut params = support::params(support::TARGET);
    params.default_query_params = Some(support::query_params(&[("default", "d")]));
    let endpoint = support::url_endpoint(&scripted, params);
    let mut request = support::request("{}");
    support::call_default(&endpoint, &mut request)
        .await
        .unwrap();
    assert_eq!(
        support::first_relay_args(&scripted).default_query_params,
        Some(support::query_params(&[("default", "d")]))
    );
}

#[tokio::test]
async fn both_arguments_stay_none_when_unset() {
    let scripted = support::scripted();
    let endpoint = support::url_endpoint(&scripted, support::params(support::TARGET));
    let mut request = support::request("{}");
    support::call_default(&endpoint, &mut request)
        .await
        .unwrap();
    let args = support::first_relay_args(&scripted);
    assert!(args.guardrails_config.is_none());
    assert!(args.default_query_params.is_none());
}
