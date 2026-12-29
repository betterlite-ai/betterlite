#![cfg(test)]

use betterlite_http::proxy::UpstreamResponse;
use http::HeaderMap;
use rstest::rstest;
use secrecy::SecretString;
use serde_json::{Map, Value};
use std::hint::black_box;

use super::{
    EdenAiVideoError, PlanInput, USE_MULTIPART_FORM_DATA, content_response, create_request,
    create_response, list_response, plan, status_response, usage_with_reported_cost,
};
use crate::edenai_common::{EDENAI_API_BASE, EdenAiEnv, MISSING_KEY_MESSAGE};
use crate::openai_base_config::Headers;
use crate::openai_video_identifiers::ids::decode_video_id_with_provider;
use crate::openai_video_identifiers::multipart::MediaBody;
use crate::videos::create::VideoCreate;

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

fn options(text: &str) -> VideoCreate {
    serde_json::from_str(text).expect("the JSON fixture")
}

fn body(text: &str) -> Vec<u8> {
    text.as_bytes().to_vec()
}

#[test]
fn multipart_is_off() {
    assert!(!black_box(USE_MULTIPART_FORM_DATA));
}

#[test]
fn plan_uses_the_eden_path_and_the_explicit_key() {
    let env = environment(Some("environment"), None);
    let headers = caller_headers(&[("Authorization", "Bearer caller"), ("x-trace", "1")]);
    let planned = plan(&PlanInput {
        model: "m",
        headers: &headers,
        api_key: Some(&key("explicit")),
        litellm_params_api_key: Some(&key("params")),
        api_base: Some("https://proxy.example/v3/"),
        env: &env,
    })
    .unwrap();
    assert_eq!(planned.url, "https://proxy.example/v3/videos");
    assert_eq!(
        planned.headers.get("Authorization").map(String::as_str),
        Some("Bearer explicit")
    );
    assert_eq!(
        planned.headers.get("x-trace").map(String::as_str),
        Some("1")
    );
    assert!(
        !planned
            .headers
            .keys()
            .any(|name| name.eq_ignore_ascii_case("content-type"))
    );
}

#[test]
fn plan_falls_back_to_the_litellm_params_key() {
    let env = environment(Some("environment"), None);
    let planned = plan(&PlanInput {
        model: "m",
        headers: &Headers::new(),
        api_key: None,
        litellm_params_api_key: Some(&key("params")),
        api_base: None,
        env: &env,
    })
    .unwrap();
    assert_eq!(planned.url, format!("{EDENAI_API_BASE}/videos"));
    assert_eq!(
        planned.headers.get("Authorization").map(String::as_str),
        Some("Bearer params")
    );
}

#[test]
fn plan_treats_an_empty_explicit_key_as_unset() {
    let env = environment(Some("environment"), None);
    let planned = plan(&PlanInput {
        model: "m",
        headers: &Headers::new(),
        api_key: Some(&key("")),
        litellm_params_api_key: Some(&key("params")),
        api_base: None,
        env: &env,
    })
    .unwrap();
    assert_eq!(
        planned.headers.get("Authorization").map(String::as_str),
        Some("Bearer params")
    );
}

#[test]
fn plan_treats_an_empty_params_key_as_unset() {
    let env = environment(Some("environment"), None);
    let planned = plan(&PlanInput {
        model: "m",
        headers: &Headers::new(),
        api_key: None,
        litellm_params_api_key: Some(&key("")),
        api_base: None,
        env: &env,
    })
    .unwrap();
    assert_eq!(
        planned.headers.get("Authorization").map(String::as_str),
        Some("Bearer environment")
    );
}

#[test]
fn plan_reads_the_environment_base() {
    let env = environment(Some("key"), Some("https://gateway.example/v3"));
    let planned = plan(&PlanInput {
        model: "m",
        headers: &Headers::new(),
        api_key: None,
        litellm_params_api_key: None,
        api_base: None,
        env: &env,
    })
    .unwrap();
    assert_eq!(planned.url, "https://gateway.example/v3/videos");
}

#[test]
fn plan_without_any_key_is_the_missing_key_error() {
    let env = environment(None, None);
    let Err(error) = plan(&PlanInput {
        model: "m",
        headers: &Headers::new(),
        api_key: None,
        litellm_params_api_key: None,
        api_base: None,
        env: &env,
    }) else {
        panic!("a missing key must fail");
    };
    assert!(matches!(&error, EdenAiVideoError::MissingKey(_)));
    assert_eq!(error.to_string(), MISSING_KEY_MESSAGE);
}

#[test]
fn create_request_keeps_a_json_reference_as_a_field() {
    let parsed = options(
        r#"{"seconds": "8", "input_reference": {"file_id": "file_1"}, "size": "1280x720"}"#,
    );
    let form = create_request("sora-2", "a cat", "https://base/v3", &parsed, None);
    assert_eq!(form.api_base, "https://base/v3");
    assert!(form.files.is_empty());
    assert_eq!(form.fields.get("model"), Some(&Value::from("sora-2")));
    assert_eq!(form.fields.get("prompt"), Some(&Value::from("a cat")));
    assert_eq!(form.fields.get("seconds"), Some(&Value::from("8")));
    assert_eq!(form.fields.get("size"), Some(&Value::from("1280x720")));
    assert_eq!(
        form.fields.get("input_reference"),
        Some(&serde_json::from_str(r#"{"file_id": "file_1"}"#).expect("the JSON fixture"))
    );
}

#[test]
fn create_request_turns_a_text_reference_into_a_file_part() {
    let parsed = options(r#"{"input_reference": "https://example/image.png"}"#);
    let form = create_request("m", "p", "https://base", &parsed, None);
    assert!(!form.fields.contains_key("input_reference"));
    assert_eq!(form.fields.get("model"), Some(&Value::from("m")));
    assert_eq!(form.fields.get("prompt"), Some(&Value::from("p")));
    assert_eq!(form.files.len(), 1);
    let part = &form.files[0];
    assert_eq!(part.field, "input_reference");
    assert_eq!(part.filename, "input_reference.png");
    assert_eq!(part.content_type, "image/png");
    let MediaBody::Text(text) = &part.body else {
        panic!("the reference is not text");
    };
    assert_eq!(*text, "https://example/image.png");
}

#[test]
fn create_request_turns_a_byte_reference_into_a_file_part() {
    let parsed = options(r#"{"input_reference": [1, 2, 3]}"#);
    let form = create_request(
        "m",
        "p",
        "https://base",
        &parsed,
        Some(MediaBody::Bytes(b"image-bytes")),
    );
    assert!(!form.fields.contains_key("input_reference"));
    assert_eq!(form.files.len(), 1);
    let part = &form.files[0];
    assert_eq!(part.field, "input_reference");
    assert_eq!(part.filename, "input_reference.png");
    assert_eq!(part.content_type, "image/png");
    let MediaBody::Bytes(bytes) = &part.body else {
        panic!("the reference is not bytes");
    };
    assert_eq!(*bytes, b"image-bytes");
}

#[test]
fn create_request_without_a_reference_sends_none() {
    let parsed = options(r#"{"seconds": "4"}"#);
    let form = create_request("m", "p", "https://base", &parsed, None);
    assert!(!form.fields.contains_key("input_reference"));
    assert!(form.files.is_empty());
}

#[test]
fn create_request_drops_a_null_reference_from_the_fields() {
    let parsed = options(r#"{"input_reference": null}"#);
    let form = create_request("m", "p", "https://base", &parsed, None);
    assert!(!form.fields.contains_key("input_reference"));
    assert!(form.files.is_empty());
}

#[test]
fn create_response_rebuilds_the_usage_with_a_zero_cost() {
    let raw = body(
        r#"{"id": "video_1", "object": "video", "status": "queued", "seconds": "8", "cost": 0}"#,
    );
    let video = create_response("sora-2", &raw, None).unwrap();
    let usage = video.usage.expect("the usage");
    assert_eq!(usage.get("duration_seconds"), Some(&Value::from(8.0_f64)));
    assert_eq!(
        usage.get("provider_reported_cost_usd"),
        Some(&Value::from(0_u32))
    );
    assert_eq!(usage.len(), 2);
}

#[test]
fn create_response_without_a_cost_keeps_the_duration_usage() {
    let raw = body(r#"{"id": "video_1", "object": "video", "status": "queued", "seconds": 4}"#);
    let video = create_response("m", &raw, None).unwrap();
    let usage = video.usage.expect("the usage");
    assert_eq!(usage.get("duration_seconds"), Some(&Value::from(4.0_f64)));
    assert_eq!(usage.get("provider_reported_cost_usd"), None);
}

#[test]
fn usage_with_reported_cost_drops_nulls_and_keeps_the_existing_entries() {
    let existing: Map<String, Value> = serde_json::from_str(
        r#"{"input_tokens": 3, "note": null, "provider_reported_cost_usd": 1.5}"#,
    )
    .expect("the JSON fixture");
    let raw = body(r#"{"cost": 0.25}"#);
    let usage = usage_with_reported_cost(Some(&existing), &raw);
    assert_eq!(usage.get("input_tokens"), Some(&Value::from(3_i32)));
    assert_eq!(usage.get("note"), None);
    assert_eq!(
        usage.get("provider_reported_cost_usd"),
        Some(&Value::from(0.25_f64))
    );
    assert_eq!(usage.len(), 2);
}

#[test]
fn usage_with_reported_cost_keeps_an_existing_cost_when_the_body_has_none() {
    let existing: Map<String, Value> =
        serde_json::from_str(r#"{"provider_reported_cost_usd": 1.5}"#).expect("the JSON fixture");
    let usage = usage_with_reported_cost(Some(&existing), b"{}");
    assert_eq!(
        usage.get("provider_reported_cost_usd"),
        Some(&Value::from(1.5_f64))
    );
}

#[test]
fn usage_with_reported_cost_reads_the_header_alias() {
    let raw = body(r#"{"x-edenai-cost": 2}"#);
    let usage = usage_with_reported_cost(None, &raw);
    assert_eq!(
        usage.get("provider_reported_cost_usd"),
        Some(&Value::from(2_u32))
    );
}

#[test]
fn status_response_keeps_the_provider_usage_and_adds_the_cost() {
    let raw = body(
        r#"{"id": "video_1", "object": "video", "status": "completed",
            "usage": {"input_tokens": 3, "note": null}, "cost": 0.5}"#,
    );
    let video = status_response(200, &raw, None, &Headers::new()).unwrap();
    let usage = video.usage.expect("the usage");
    assert_eq!(usage.get("input_tokens"), Some(&Value::from(3_i32)));
    assert_eq!(usage.get("note"), None);
    assert_eq!(
        usage.get("provider_reported_cost_usd"),
        Some(&Value::from(0.5_f64))
    );
}

#[test]
fn status_response_without_usage_or_cost_still_writes_the_usage() {
    let raw = body(r#"{"id": "video_1", "object": "video", "status": "queued"}"#);
    let video = status_response(200, &raw, None, &Headers::new()).unwrap();
    assert_eq!(video.usage, Some(Map::new()));
}

#[rstest]
#[case::status("status")]
#[case::content("content")]
#[case::list("list")]
fn video_get_rejects_redirect(#[case] endpoint: &str) {
    let raw = UpstreamResponse {
        status: 302,
        headers: HeaderMap::new(),
        body: b"redirected".to_vec(),
    };
    let headers = Headers::new();
    let error = match endpoint {
        "status" => status_response(raw.status, &raw.body, None, &headers).unwrap_err(),
        "content" => content_response(&raw).unwrap_err(),
        "list" => list_response(raw.status, &raw.body, None, &headers).unwrap_err(),
        _ => panic!("unexpected fixture endpoint"),
    };
    let EdenAiVideoError::EdenAi(failure) = error else {
        panic!("expected an Eden AI status error");
    };
    assert_eq!(failure.status_code, 302);
    assert_eq!(failure.message, "redirected");
}

#[test]
fn status_response_fails_before_reading_a_4xx_body() {
    let headers = caller_headers(&[("x-request-id", "1")]);
    let error = status_response(404, b"not json", None, &headers).unwrap_err();
    let EdenAiVideoError::EdenAi(failure) = error else {
        panic!("the error is not an EdenAiError");
    };
    assert_eq!(failure.status_code, 404);
    assert_eq!(failure.message, "not json");
    assert_eq!(
        failure.headers.get("x-request-id").map(String::as_str),
        Some("1")
    );
}

#[test]
fn status_response_fails_before_reading_a_5xx_body() {
    let error = status_response(500, b"\xff", None, &Headers::new()).unwrap_err();
    let EdenAiVideoError::EdenAi(failure) = error else {
        panic!("the error is not an EdenAiError");
    };
    assert_eq!(failure.status_code, 500);
    assert_eq!(failure.message, "1 bytes that are not UTF-8");
}

#[test]
fn content_response_returns_the_body_on_success() {
    let bytes = content_response(&UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: b"video-bytes".to_vec(),
    })
    .unwrap();
    assert_eq!(bytes, b"video-bytes");
}

#[test]
fn content_response_fails_before_reading_an_error_body() {
    let error = content_response(&UpstreamResponse {
        status: 401,
        headers: HeaderMap::new(),
        body: b"denied".to_vec(),
    })
    .unwrap_err();
    let EdenAiVideoError::EdenAi(failure) = error else {
        panic!("the error is not an EdenAiError");
    };
    assert_eq!(failure.status_code, 401);
}

#[test]
fn list_response_wraps_ids_on_success() {
    let raw = body(
        r#"{"object": "list", "data": [{"id": "video_1", "model": "sora-2"}], "has_more": false}"#,
    );
    let list = list_response(200, &raw, Some("edenai"), &Headers::new()).unwrap();
    assert_eq!(list.data.len(), 1);
    let decoded = decode_video_id_with_provider(list.data[0].id.as_deref().unwrap());
    assert_eq!(decoded.video_id, "video_1");
    assert_eq!(decoded.custom_llm_provider.as_deref(), Some("edenai"));
    assert_eq!(decoded.model_id.as_deref(), Some("sora-2"));
}

#[test]
fn list_response_fails_before_reading_an_error_body() {
    let error = list_response(503, b"not json", None, &Headers::new()).unwrap_err();
    let EdenAiVideoError::EdenAi(failure) = error else {
        panic!("the error is not an EdenAiError");
    };
    assert_eq!(failure.status_code, 503);
    assert_eq!(failure.message, "not json");
}

#[test]
fn usage_with_reported_cost_ignores_a_non_numeric_cost() {
    let raw = body(r#"{"cost": "free"}"#);
    let usage = usage_with_reported_cost(None, &raw);
    assert!(usage.is_empty());
}

#[test]
fn usage_keeps_the_decimal_cost_exact() {
    let usage = usage_with_reported_cost(None, br#"{"cost":0.1234567890123456789}"#);
    assert_eq!(
        usage["provider_reported_cost_usd"].to_string(),
        "0.1234567890123456789"
    );
}
