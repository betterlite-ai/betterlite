use axum::body::to_bytes;
use axum::http::StatusCode;
use axum::response::Response;
use rstest::rstest;

use super::{assert_refused, posted};

async fn assert_mock_response(response: Response, expected: StatusCode, field: &str) {
    if expected == StatusCode::BAD_REQUEST {
        assert_refused(response, field).await;
    } else {
        assert_eq!(response.status(), expected);
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        let text = str::from_utf8(&bytes).unwrap();
        assert!(text.contains(r#""embedding":[0.1]"#), "{text}");
    }
}

#[rstest]
#[case::mistral("mistral-embed", StatusCode::OK)]
#[case::before_catalog("amazon.titan-embed-text-v1", StatusCode::OK)]
#[case::after_prefix("watsonx/mistral-embed", StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn mock_uses_the_api_base_before_the_model_catalog(
    #[case] model: &str,
    #[case] expected: StatusCode,
    #[values(false, true)] routed: bool,
    #[values(false, true)] inherited: bool,
) {
    let explicit = r#"{"model":"emb","input":"a","encoding_format":"float"}"#;
    let (options, body) = if inherited {
        (", encoding_format: float", r#"{"model":"emb","input":"a"}"#)
    } else {
        ("", explicit)
    };
    let list = format!(
        "- model_name: emb\n  litellm_params: {{model: {model}, api_base: 'https://api.mistral.ai/v1', mock_response: [0.1]{options}}}\n"
    );
    let response = posted(&list, routed, body).await;
    assert_mock_response(response, expected, "encoding_format").await;
}

#[rstest]
#[case::bedrock("cohere.embed-english-v3", StatusCode::OK)]
#[case::cohere("embed-english-v3.0", StatusCode::OK)]
#[case::titan_v1("amazon.titan-embed-text-v1", StatusCode::BAD_REQUEST)]
#[case::declared("watsonx/cohere.embed-english-v3", StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn mock_checks_dimensions_against_the_inferred_provider(
    #[case] model: &str,
    #[case] expected: StatusCode,
    #[values(false, true)] routed: bool,
) {
    let list =
        format!("- model_name: emb\n  litellm_params: {{model: {model}, mock_response: [0.1]}}\n");
    let body = r#"{"model":"emb","input":"a","dimensions":8}"#;
    let response = posted(&list, routed, body).await;
    assert_mock_response(response, expected, "dimensions").await;
}

#[rstest]
#[case::unsupported("", StatusCode::BAD_REQUEST)]
#[case::drop(r#","drop_params":true"#, StatusCode::OK)]
#[case::named(
    r#","additional_drop_params":["user","encoding_format"]"#,
    StatusCode::OK
)]
#[tokio::test]
async fn mock_checks_named_parameters_before_returning_a_response(
    #[case] policy: &str,
    #[case] expected: StatusCode,
    #[values("gemini/text-embedding-004", "lm_studio/embed", "watsonx/embed")] model: &str,
    #[values("user", "encoding_format")] name: &str,
    #[values(false, true)] routed: bool,
) {
    let list =
        format!("- model_name: emb\n  litellm_params: {{model: {model}, mock_response: [0.1]}}\n");
    let body = format!(r#"{{"model":"emb","input":"a","{name}":"int8"{policy}}}"#);
    let response = posted(&list, routed, &body).await;
    assert_mock_response(response, expected, name).await;
}

// utils.py checks Volcengine's OpenAI names alone, so extra_body passes under either drop policy
#[rstest]
#[tokio::test]
async fn volcengine_mocks_accept_extra_body_under_either_policy(
    #[values("", r#","drop_params":true"#)] policy: &str,
    #[values(false, true)] routed: bool,
) {
    let list = "- model_name: emb\n  litellm_params: {model: volcengine/doubao-embedding, mock_response: [0.1]}\n";
    let body = format!(r#"{{"model":"emb","input":"a","extra_body":{{"user":"u"}}{policy}}}"#);
    let response = posted(list, routed, &body).await;
    assert_mock_response(response, StatusCode::OK, "user").await;
}

#[rstest]
#[case::unsupported("", StatusCode::BAD_REQUEST)]
#[case::drop(", drop_params: true", StatusCode::OK)]
#[case::remove(", additional_drop_params: [user]", StatusCode::OK)]
#[tokio::test]
async fn deployment_options_are_checked_before_answering_a_mock(
    #[case] policy: &str,
    #[case] expected: StatusCode,
    #[values("mistral/mistral-embed", "gemini/text-embedding-004", "watsonx/embed")] model: &str,
    #[values(false, true)] routed: bool,
) {
    let list = format!(
        "- model_name: emb\n  litellm_params: {{model: {model}, mock_response: [0.1], user: row{policy}}}\n"
    );
    let body = r#"{"model":"emb","input":"hello"}"#;
    let response = posted(&list, routed, body).await;
    assert_mock_response(response, expected, "user").await;
}
