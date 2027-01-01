#![cfg(test)]

use betterlite_error::envelope::WireField;
use secrecy::SecretString;
use serde_json::Value;

use super::media::embedded_error_status;
use super::{
    PlanInput, SUPPORTED_PARAMS, map_openai_params, plan, request_body, transform_response,
};
use crate::edenai_common::{EDENAI_API_BASE, EdenAiEnv, RESPONSE_COST_HEADER};
use crate::image_generation::reply::ImageReplyError;
use crate::openai_base_config::{Headers, Object};

const NOW: i64 = 1_700_000_000;

fn key(text: &str) -> SecretString {
    SecretString::from(text.to_owned())
}

fn environment(api_key: Option<&str>, api_base: Option<&str>) -> EdenAiEnv {
    EdenAiEnv {
        api_key: api_key.map(key),
        api_base: api_base.map(str::to_owned),
        global_api_key: None,
    }
}

fn caller_headers(pairs: &[(&str, &str)]) -> Headers {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn object(text: &str) -> Object {
    serde_json::from_str(text).expect("the JSON fixture")
}

#[test]
fn supported_params_are_the_ten_eden_keys_in_order() {
    assert_eq!(
        SUPPORTED_PARAMS,
        [
            "background",
            "moderation",
            "n",
            "output_compression",
            "output_format",
            "quality",
            "response_format",
            "size",
            "style",
            "user"
        ]
    );
}

#[test]
fn map_openai_params_overlays_only_the_supported_keys() {
    let optional = object(r#"{"quality": "low", "custom": 1}"#);
    let non_default = object(r#"{"n": 2, "size": "1024x1024", "unknown": 3, "quality": "high"}"#);
    let mapped = map_openai_params(&non_default, &optional);
    assert_eq!(
        mapped,
        object(r#"{"quality": "high", "custom": 1, "n": 2, "size": "1024x1024"}"#)
    );
}

#[test]
fn map_openai_params_without_non_defaults_keeps_the_optional_params() {
    let optional = object(r#"{"user": "alice"}"#);
    assert_eq!(
        map_openai_params(&Object::new(), &optional),
        object(r#"{"user": "alice"}"#)
    );
}

#[test]
fn plan_uses_the_eden_path_and_json_headers() {
    let env = environment(Some("environment"), None);
    let headers = caller_headers(&[("content-type", "text/plain"), ("x-trace", "1")]);
    let planned = plan(&PlanInput {
        model: "m",
        headers: &headers,
        api_key: Some(&key("explicit")),
        api_base: Some("https://proxy.example/v3/"),
        env: &env,
    })
    .unwrap();
    assert_eq!(planned.url, "https://proxy.example/v3/images/generations");
    assert_eq!(
        planned.headers.get("Authorization").map(String::as_str),
        Some("Bearer explicit")
    );
    assert_eq!(
        planned.headers.get("Content-Type").map(String::as_str),
        Some("application/json")
    );
    assert_eq!(
        planned.headers.get("x-trace").map(String::as_str),
        Some("1")
    );
    assert_eq!(
        planned
            .headers
            .keys()
            .filter(|name| name.eq_ignore_ascii_case("content-type"))
            .count(),
        1
    );
}

#[test]
fn plan_reads_the_environment_key_and_base() {
    let env = environment(Some("environment"), Some("https://gateway.example/v3"));
    let planned = plan(&PlanInput {
        model: "m",
        headers: &Headers::new(),
        api_key: None,
        api_base: None,
        env: &env,
    })
    .unwrap();
    assert_eq!(planned.url, "https://gateway.example/v3/images/generations");
    assert_eq!(
        planned.headers.get("Authorization").map(String::as_str),
        Some("Bearer environment")
    );
}

#[test]
fn plan_uses_the_default_base_without_any_base() {
    let env = environment(Some("key"), None);
    let planned = plan(&PlanInput {
        model: "m",
        headers: &Headers::new(),
        api_key: None,
        api_base: None,
        env: &env,
    })
    .unwrap();
    assert_eq!(planned.url, format!("{EDENAI_API_BASE}/images/generations"));
}

#[test]
fn plan_without_a_key_is_the_missing_key_error() {
    let env = environment(None, None);
    let Err(error) = plan(&PlanInput {
        model: "m",
        headers: &Headers::new(),
        api_key: None,
        api_base: None,
        env: &env,
    }) else {
        panic!("a missing key must fail");
    };
    assert_eq!(error.status_code, 401);
}

#[test]
fn request_body_holds_the_model_the_prompt_and_the_optional_params() {
    let body = request_body(
        "gpt-image-1",
        "a cat",
        &object(r#"{"n": 2, "size": "1024x1024"}"#),
    );
    assert_eq!(body.get("model"), Some(&Value::from("gpt-image-1")));
    assert_eq!(body.get("prompt"), Some(&Value::from("a cat")));
    assert_eq!(body.get("n"), Some(&Value::from(2_i32)));
    assert_eq!(body.get("size"), Some(&Value::from("1024x1024")));
    assert_eq!(body.len(), 4);
}

#[test]
fn request_body_lets_the_optional_params_override_the_model_and_prompt() {
    let body = request_body(
        "gpt-image-1",
        "a cat",
        &object(r#"{"model": "other", "prompt": "other"}"#),
    );
    assert_eq!(body.get("model"), Some(&Value::from("other")));
    assert_eq!(body.get("prompt"), Some(&Value::from("other")));
}

#[test]
fn transform_response_reads_the_image_and_lifts_the_cost() {
    let body = br#"{"created": 123, "data": [{"b64_json": "aGk="}],
        "usage": {"input_tokens": 1, "output_tokens": 2, "total_tokens": 3}, "cost": 0.25}"#;
    let reply = transform_response(body, NOW).unwrap();
    assert_eq!(reply.reply.created, 123);
    assert_eq!(reply.reply.data.len(), 1);
    assert_eq!(reply.reply.data[0].b64_json.as_deref(), Some("aGk="));
    assert_eq!(reply.reply.usage.input_tokens, 1);
    assert_eq!(reply.reply.usage.output_tokens, 2);
    assert_eq!(reply.reply.usage.total_tokens, 3);
    let additional: Value =
        serde_json::to_value(reply.hidden_params.get("additional_headers").unwrap()).unwrap();
    assert_eq!(additional[RESPONSE_COST_HEADER], Value::from(0.25_f64));
}

#[test]
fn transform_response_fills_a_missing_created_from_the_clock() {
    let body = br#"{"data": []}"#;
    let reply = transform_response(body, NOW).unwrap();
    assert_eq!(reply.reply.created, NOW);
    assert!(reply.reply.data.is_empty());
}

#[test]
fn transform_response_without_a_cost_leaves_hidden_params_empty() {
    let body = br#"{"data": [{"url": "https://example/image.png"}]}"#;
    let reply = transform_response(body, NOW).unwrap();
    assert_eq!(
        reply.reply.data[0].url.as_deref(),
        Some("https://example/image.png")
    );
    assert!(reply.hidden_params.is_empty());
}

#[test]
fn transform_response_reads_the_cost_through_the_header_alias() {
    let body = br#"{"data": [], "x-edenai-cost": 1}"#;
    let reply = transform_response(body, NOW).unwrap();
    let additional: Value =
        serde_json::to_value(reply.hidden_params.get("additional_headers").unwrap()).unwrap();
    assert_eq!(additional[RESPONSE_COST_HEADER], Value::from(1_i32));
}

#[test]
fn transform_response_maps_an_error_object_to_the_reply_error() {
    let body = br#"{"error": {"message": "slow down", "code": 429}}"#;
    let error = transform_response(body, NOW).unwrap_err();
    let ImageReplyError::ResponseObject { status, message } = error else {
        panic!("the error is not a response object error");
    };
    assert_eq!(status, 429);
    assert_eq!(message, "slow down");
}

#[test]
fn transform_response_maps_invalid_json_to_the_reply_error() {
    let error = transform_response(b"not json", NOW).unwrap_err();
    assert!(matches!(&error, ImageReplyError::Json(_)));
}

#[rstest::rstest]
#[case::no_code(422, "slow down", 400)]
#[case::request_timed_out(422, "Request timed out", 408)]
#[case::timeout_error(429, "a Request Timeout Error here", 408)]
#[case::generating(500, "Timed out generating response", 408)]
#[case::read_timed_out(400, "The read operation timed out", 408)]
#[case::rate_limit(429, "slow down", 429)]
#[case::bad_request(400, "slow down", 400)]
#[case::unprocessable_423(423, "locked", 423)]
#[case::lower_case_timeout(422, "request timed out", 400)]
#[case::rate_limit_message(422, "Rate limit exceeded", 429)]
#[case::model_not_found(422, "invalid_request_error model_not_found", 404)]
#[case::a_timeout_occurred(422, "A timeout occurred", 408)]
#[case::not_found_status(404, "gone", 404)]
#[case::gateway_timeout(504, "late", 504)]
fn embedded_error_status_follows_exception_type(
    #[case] status: u16,
    #[case] message: &str,
    #[case] expected: u16,
) {
    assert_eq!(embedded_error_status(status, message).0, expected);
}

#[rstest::rstest]
#[case::rate_limit(422, "Rate limit exceeded", 429, WireField::Text("throttling_error".to_owned()))]
#[case::mistral_stream(422, "Mistral API raised a streaming error", 500, WireField::Null)]
#[case::a_timeout_occurred(422, "A timeout occurred", 408, WireField::Null)]
#[case::timeout_phrase(422, "Request timed out", 408, WireField::Null)]
#[case::not_found(422, "invalid_request_error model_not_found", 404, WireField::Null)]
fn embedded_error_status_keeps_the_class_type(
    #[case] status: u16,
    #[case] message: &str,
    #[case] expected: u16,
    #[case] error_type: WireField,
) {
    assert_eq!(
        embedded_error_status(status, message),
        (expected, error_type)
    );
}
