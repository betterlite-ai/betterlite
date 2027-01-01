use axum::body::to_bytes;
use axum::http::StatusCode;
use axum::response::Response;
use rstest::rstest;

use super::{AZURE_ANSWER, assert_refused, json_server, posted};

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

#[rstest]
#[case::missing_base("api_key: own", "Missing API Base")]
#[case::missing_key("api_base: 'http://127.0.0.1:9/v1'", "Missing API Key")]
#[tokio::test]
async fn openai_like_requires_both_settings_before_dispatch(
    #[case] setting: &str,
    #[case] missing: &str,
    #[values(false, true)] routed: bool,
) {
    let list =
        format!("- model_name: emb\n  litellm_params: {{model: openai_like/embed, {setting}}}\n");
    let body = r#"{"model":"emb","input":"hello","headers":{"x-api-key":"sensitive"}}"#;
    let response = posted(&list, routed, body).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let text = str::from_utf8(&bytes).unwrap();
    assert!(text.contains(missing), "{text}");
    assert!(!text.contains("sensitive"));
}

#[rstest]
#[tokio::test]
async fn openai_like_url_credentials_replace_the_bearer_key(#[values(false, true)] routed: bool) {
    let upstream = json_server(AZURE_ANSWER);
    let list = format!(
        "- model_name: emb\n  litellm_params: {{model: openai_like/embed, api_key: own, api_base: 'http://user:pass@{}/v1'}}\n",
        upstream.address
    );
    let body = r#"{"model":"emb","input":"hello"}"#;
    assert_eq!(posted(&list, routed, body).await.status(), StatusCode::OK);
    let sent = upstream.finish().unwrap();
    let mut auth = sent.head.lines().filter_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("authorization")
            .then(|| value.trim())
    });
    assert_eq!(auth.next(), Some("Basic dXNlcjpwYXNz"));
    assert_eq!(auth.next(), None);
}

#[rstest]
#[tokio::test]
async fn hosted_vllm_sends_only_caller_headers_and_accepts_free_text(
    #[values(false, true)] routed: bool,
) {
    let upstream = json_server(AZURE_ANSWER);
    let list = format!(
        "- model_name: emb\n  litellm_params: {{model: hosted_vllm/embed-up, api_base: 'http://{}/v1', api_key: own, default_headers: {{x-internal: private}}, headers: {{x-row: keep, x-over: row}}, encoding_format: int8}}\n",
        upstream.address
    );
    let body = r#"{"model":"emb","input":"hello","extra_headers":{"x-over":"call"}}"#;
    assert_eq!(posted(&list, routed, body).await.status(), StatusCode::OK);
    let sent = upstream.finish().unwrap();
    let head = sent.head.to_lowercase();
    assert!(head.contains("x-row: keep"));
    assert!(head.contains("x-over: call"));
    assert!(!head.contains("x-internal"));
    assert!(!sent.body.contains("headers"));
    assert!(
        sent.body.contains(r#""encoding_format":"int8""#),
        "{}",
        sent.body
    );
}

#[rstest]
#[tokio::test]
async fn mistral_extra_body_overrides_literal_none_and_keeps_the_selected_model(
    #[values(false, true)] routed: bool,
) {
    let upstream = json_server(AZURE_ANSWER);
    let list = format!(
        "- model_name: emb\n  litellm_params: {{model: mistral/mistral-embed, api_base: 'http://{}/v1', api_key: own}}\n",
        upstream.address
    );
    let body = r#"{"model":"emb","input":"hello","encoding_format":"none","extra_body":{"encoding_format":"float","model":"other","truncate":true}}"#;
    assert_eq!(posted(&list, routed, body).await.status(), StatusCode::OK);
    let sent = upstream.finish().unwrap().body;
    assert!(sent.contains(r#""model":"mistral-embed""#), "{sent}");
    assert!(sent.contains(r#""encoding_format":"float""#), "{sent}");
    assert!(sent.contains(r#""truncate":true"#), "{sent}");
    assert!(!sent.contains("extra_body"));
    assert!(!sent.contains("none"));
}

#[rstest]
#[case::lm_studio("lm_studio", AZURE_ANSWER)]
#[case::ollama("ollama", r#"{"embeddings":[[0.1]],"prompt_eval_count":1}"#)]
#[tokio::test]
async fn live_self_hosted_calls_reject_or_drop_free_text_before_dispatch(
    #[case] provider: &str,
    #[case] answer: &str,
    #[values(false, true)] routed: bool,
) {
    let upstream = json_server(answer);
    let list = format!(
        "- model_name: emb\n  litellm_params: {{model: {provider}/embed-up, api_base: 'http://{}', api_key: own, encoding_format: int8}}\n",
        upstream.address
    );
    let strict = r#"{"model":"emb","input":"strict"}"#;
    let response = posted(&list, routed, strict).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let dropping = r#"{"model":"emb","input":"dropping","drop_params":true}"#;
    assert_eq!(
        posted(&list, routed, dropping).await.status(),
        StatusCode::OK
    );
    let sent = upstream.finish().unwrap().body;
    assert!(sent.contains("dropping"), "{sent}");
    assert!(!sent.contains("encoding_format"));
    assert!(!sent.contains("drop_params"));
}

#[rstest]
#[tokio::test]
async fn llamafile_keeps_a_free_text_format_beside_the_shared_headers(
    #[values(false, true)] routed: bool,
) {
    let upstream = json_server(AZURE_ANSWER);
    let list = format!(
        "- model_name: emb\n  litellm_params: {{model: llamafile/embed-up, api_base: 'http://{}/v1', api_key: own, headers: {{x-row: keep}}}}\n",
        upstream.address
    );
    let body = r#"{"model":"emb","input":"hello","encoding_format":"int8"}"#;
    assert_eq!(posted(&list, routed, body).await.status(), StatusCode::OK);
    let sent = upstream.finish().unwrap().body;
    assert!(sent.contains(r#""encoding_format":"int8""#), "{sent}");
    assert!(
        sent.contains(r#""extra_headers":{"x-row":"keep"}"#),
        "{sent}"
    );
    assert!(!sent.contains("extra_body"));
}
