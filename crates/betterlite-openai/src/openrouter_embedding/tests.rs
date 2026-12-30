#![cfg(test)]

use std::fs;
use std::path::PathBuf;
use std::str::from_utf8;

use betterlite_prompts::arguments::json::{Json, Object};
use secrecy::SecretString;

use super::{
    EmbeddingDecodeError, SUPPORTED_OPENAI_PARAMS, get_complete_url, map_openai_params,
    transform_embedding_request, transform_embedding_response, validate_environment,
};
use crate::embedding::{EmbeddingInput, EmbeddingResponse, EmbeddingVector};
use crate::openai_base_config::Headers;

fn key(value: &str) -> SecretString {
    SecretString::from(value.to_owned())
}

fn decode(raw: &[u8]) -> Result<EmbeddingResponse, EmbeddingDecodeError> {
    transform_embedding_response(raw, &mut |_text| {})
}

#[test]
fn validate_environment_sets_the_openrouter_headers() {
    let headers = validate_environment(Headers::new(), None, None, None);
    assert_eq!(
        headers,
        Headers::from([
            (
                String::from("HTTP-Referer"),
                String::from("https://litellm.ai")
            ),
            (String::from("X-Title"), String::from("liteLLM")),
            (
                String::from("Content-Type"),
                String::from("application/json")
            ),
        ])
    );
}

#[test]
fn validate_environment_reads_the_site_and_app_names() {
    let headers = validate_environment(
        Headers::new(),
        Some(&key("sk-or")),
        Some("https://example.com"),
        Some("my app"),
    );
    assert_eq!(
        headers.get("HTTP-Referer").map(String::as_str),
        Some("https://example.com")
    );
    assert_eq!(headers.get("X-Title").map(String::as_str), Some("my app"));
    assert_eq!(
        headers.get("Authorization").map(String::as_str),
        Some("Bearer sk-or")
    );
}

#[test]
fn validate_environment_treats_an_empty_name_and_key_as_unset() {
    let headers = validate_environment(Headers::new(), Some(&key("")), Some(""), Some(""));
    assert_eq!(
        headers.get("HTTP-Referer").map(String::as_str),
        Some("https://litellm.ai")
    );
    assert_eq!(headers.get("X-Title").map(String::as_str), Some("liteLLM"));
    assert!(!headers.contains_key("Authorization"));
}

#[test]
fn validate_environment_overlays_the_caller_headers_case_sensitively() {
    let caller = Headers::from([(String::from("content-type"), String::from("text/plain"))]);
    let headers = validate_environment(caller, None, None, None);
    assert_eq!(
        headers.get("Content-Type").map(String::as_str),
        Some("application/json")
    );
    assert_eq!(
        headers.get("content-type").map(String::as_str),
        Some("text/plain")
    );
    assert_eq!(headers.len(), 4);
}

#[rstest::rstest]
#[case::default_base(None, "https://openrouter.ai/api/v1/embeddings")]
#[case::empty_base(Some(""), "https://openrouter.ai/api/v1/embeddings")]
#[case::trailing_slashes(
    Some("https://proxy.example/v1///"),
    "https://proxy.example/v1/embeddings"
)]
fn get_complete_url_appends_the_endpoint(#[case] base: Option<&str>, #[case] expected: &str) {
    assert_eq!(get_complete_url(base), expected);
}

#[test]
fn transform_embedding_request_wraps_a_string_and_strips_one_prefix() {
    let input = EmbeddingInput::Text(String::from("hello"));
    let body = transform_embedding_request(
        "openrouter/google/gemini-embedding-001",
        &input,
        &Object::new(),
    );
    assert_eq!(
        body.get("model"),
        Some(&Json::Text(String::from("google/gemini-embedding-001")))
    );
    assert_eq!(
        body.get("input"),
        Some(&Json::List(vec![Json::Text(String::from("hello"))]))
    );
}

#[test]
fn transform_embedding_request_strips_only_a_leading_prefix() {
    let input = EmbeddingInput::Texts(vec![String::from("a"), String::from("b")]);
    let body = transform_embedding_request("x/openrouter/y", &input, &Object::new());
    assert_eq!(
        body.get("model"),
        Some(&Json::Text(String::from("x/openrouter/y")))
    );
    assert_eq!(
        body.get("input"),
        Some(&Json::List(vec![
            Json::Text(String::from("a")),
            Json::Text(String::from("b"))
        ]))
    );
}

#[test]
fn transform_embedding_request_passes_token_inputs_as_numbers() {
    let input = EmbeddingInput::TokenLists(vec![vec![1, 2], vec![3]]);
    let body = transform_embedding_request("m", &input, &Object::new());
    let Json::List(lists) = body.get("input").unwrap() else {
        panic!("input is not a list");
    };
    assert_eq!(lists.len(), 2);
    assert_eq!(
        lists[0],
        Json::List(vec![
            Json::Number(serde_json::Number::from(1_i32)),
            Json::Number(serde_json::Number::from(2_i32))
        ])
    );
}

#[test]
fn transform_embedding_request_lets_an_option_win() {
    let input = EmbeddingInput::Text(String::from("hello"));
    let optional = Object::from([
        (String::from("model"), Json::Text(String::from("other"))),
        (
            String::from("input"),
            Json::List(vec![Json::Text(String::from("given"))]),
        ),
    ]);
    let body = transform_embedding_request("m", &input, &optional);
    assert_eq!(body.get("model"), Some(&Json::Text(String::from("other"))));
    assert_eq!(body.get("input"), Some(&optional["input"]));
}

#[test]
fn supported_params_are_the_four_embedding_names() {
    assert_eq!(
        SUPPORTED_OPENAI_PARAMS,
        ["timeout", "dimensions", "encoding_format", "user"]
    );
}

#[test]
fn map_openai_params_keeps_the_four_and_drops_the_rest() {
    let requested = Object::from([
        (
            String::from("dimensions"),
            Json::Number(serde_json::Number::from(8_i32)),
        ),
        (String::from("user"), Json::Text(String::from("u"))),
        (
            String::from("temperature"),
            Json::Number(serde_json::Number::from(1_i32)),
        ),
    ]);
    let mut optional = Object::new();
    map_openai_params(&requested, &mut optional);
    assert_eq!(optional.len(), 2);
    assert!(optional.contains_key("dimensions"));
    assert!(optional.contains_key("user"));
    assert!(!optional.contains_key("temperature"));
}

#[test]
fn transform_embedding_response_reads_the_standard_reply() {
    let raw = br#"{"object":"list","data":[{"object":"embedding","embedding":[0.1,0.2],"index":0}],"model":"m","usage":{"prompt_tokens":2,"total_tokens":2}}"#;
    let response = decode(raw).unwrap();
    assert_eq!(response.object, "list");
    assert_eq!(response.data.len(), 1);
    assert_eq!(response.usage.total_tokens, 2);
}

#[test]
fn transform_embedding_response_keeps_a_scalar_score() {
    let raw = br#"{"object":"list","data":[{"object":"embedding","embedding":1,"index":0}],"model":"m","usage":{"prompt_tokens":1,"total_tokens":1}}"#;
    let response = decode(raw).unwrap();
    let EmbeddingVector::Score(score) = &response.data[0].embedding else {
        panic!("expected a scalar score");
    };
    assert_eq!(score.value, serde_json::Number::from(1_u8));
}

#[rstest::rstest]
#[case::invalid_json("{", true)]
#[case::empty("", true)]
#[case::array("[]", false)]
#[case::missing_usage(r#"{"object":"list","data":[],"model":"m"}"#, false)]
#[case::wrong_vector(
    r#"{"object":"list","data":[{"object":"embedding","embedding":{},"index":0}],"model":"m","usage":{"prompt_tokens":1,"total_tokens":1}}"#,
    false
)]
fn transform_embedding_response_reports_the_failure_kind(#[case] raw: &str, #[case] json: bool) {
    let error = decode(raw.as_bytes()).unwrap_err();
    if json {
        assert!(matches!(error, EmbeddingDecodeError::Json { .. }));
    } else {
        assert!(matches!(error, EmbeddingDecodeError::Shape { .. }));
    }
}

#[rstest::rstest]
#[case::numeric_code(
    r#"{"error": {"message": "rate limited", "code": 429}}"#,
    429,
    "rate limited"
)]
#[case::missing_code(r#"{"error": {"message": "bad model"}}"#, 422, "bad model")]
#[case::string_code(
    r#"{"error": {"message": "bad model", "code": "429"}}"#,
    422,
    "bad model"
)]
#[case::null_code(
    r#"{"error": {"message": "bad model", "code": null}}"#,
    422,
    "bad model"
)]
#[case::empty_message(r#"{"error": {"message": "", "code": 500}}"#, 500, "")]
#[case::string_error(r#"{"error": "boom"}"#, 422, "Error in response object")]
fn transform_embedding_response_raises_a_provider_error(
    #[case] raw: &str,
    #[case] status_code: u16,
    #[case] message: &str,
) {
    let error = decode(raw.as_bytes()).unwrap_err();
    let EmbeddingDecodeError::Provider {
        message: text,
        status_code: status,
    } = error
    else {
        panic!("the reply did not raise a provider error");
    };
    assert_eq!(status, status_code);
    assert_eq!(text, message);
}

#[rstest::rstest]
#[case::empty_object(
    r#"{"object":"list","data":[],"model":"m","usage":{"prompt_tokens":0,"total_tokens":0},"error":{}}"#
)]
#[case::null_error(
    r#"{"object":"list","data":[],"model":"m","usage":{"prompt_tokens":0,"total_tokens":0},"error":null}"#
)]
#[case::empty_string(
    r#"{"object":"list","data":[],"model":"m","usage":{"prompt_tokens":0,"total_tokens":0},"error":""}"#
)]
fn transform_embedding_response_ignores_an_empty_error(#[case] raw: &str) {
    let response = decode(raw.as_bytes()).unwrap();
    assert_eq!(response.model, "m");
}

#[test]
fn transform_embedding_response_hands_the_text_to_the_post_call_hook() {
    let mut seen = Vec::new();
    let raw =
        br#"{"object":"list","data":[],"model":"m","usage":{"prompt_tokens":0,"total_tokens":0}}"#;
    let response =
        transform_embedding_response(raw, &mut |text| seen.push(text.to_owned())).unwrap();
    assert_eq!(seen, vec![from_utf8(raw).unwrap().to_owned()]);
    assert_eq!(response.model, "m");
}

#[test]
fn transform_embedding_response_decodes_an_invalid_body_after_the_hook() {
    let mut called = false;
    let error = transform_embedding_response(b"not json", &mut |_text| called = true).unwrap_err();
    assert!(called);
    assert!(matches!(error, EmbeddingDecodeError::Json { .. }));
}

#[rstest::rstest]
fn replays_the_openrouter_embedding_reply_corpus(
    #[files("fuzz/corpus/openrouter_embedding_reply/*")] path: PathBuf,
) {
    let bytes = fs::read(path).expect("corpus file");
    let _reply = decode(&bytes);
}
