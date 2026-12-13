use std::collections::BTreeMap;
use std::time::Duration;

use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::error::FixtureError;
use rstest::rstest;

use super::{
    CREATE, RESULT, SEARCH, assert_error, finish, gateway, post, provider, reply, send, serve,
};

const MOCK_SEARCH: &str = r#"{"query":"hello","mock_testing_rate_limit_error":true}"#;

#[rstest]
#[case::search(SEARCH, MOCK_SEARCH, RESULT)]
#[case::create(
    "/v1/vector_stores",
    r#"{"name":"notes","mock_testing_rate_limit_error":null}"#,
    CREATE
)]
#[tokio::test]
async fn mock_controls_default_to_off(
    #[case] path: &str,
    #[case] payload: &str,
    #[case] answer: &str,
) {
    let (app, server) = provider("200 OK", answer);
    let (_, body) = send(&app, post(path, payload), StatusCode::BAD_REQUEST).await;
    assert_error(&body, "invalid_request_error", "400", &JsonValue::Null);
    let message = body
        .pointer("/error/message")
        .and_then(JsonValue::as_str)
        .unwrap();
    assert!(message.contains("mock_testing_rate_limit_error"));
    assert_eq!(
        body.pointer("/error/provider_specific_fields/error"),
        body.pointer("/error/message")
    );
    assert!(matches!(finish(server).await, Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn mock_opt_in_allows_search() {
    let answer = reply("200 OK", &[("content-type", "application/json")], RESULT);
    let server = serve(answer, Duration::ZERO).unwrap();
    let config = format!(
        "  dangerously_allow_mock_testing_request_params: true\nlitellm_settings:\n  api_base: http://{}/v1\n  api_key: sk-provider",
        server.address
    );
    let app = gateway(&config, BTreeMap::new());
    send(&app, post(SEARCH, MOCK_SEARCH), StatusCode::OK).await;
    let wire = finish(server).await.unwrap();
    assert_eq!(wire.line, "POST /v1/vector_stores/vs_a/search HTTP/1.1");
    assert!(!wire.body.contains("mock_testing_rate_limit_error"));
}

#[tokio::test]
async fn override_limits_slow_search() {
    let answer = reply("200 OK", &[("content-type", "application/json")], RESULT);
    let server = serve(answer, Duration::from_secs(2)).unwrap();
    let config = format!(
        "litellm_settings:\n  api_base: http://{}/v1\n  api_key: sk-provider",
        server.address
    );
    let app = gateway(&config, BTreeMap::new());
    let payload = r#"{"query":"hello","router_settings_override":{"timeout":1}}"#;
    send(&app, post(SEARCH, payload), StatusCode::REQUEST_TIMEOUT).await;
    let wire = finish(server).await.unwrap();
    assert_eq!(wire.line, "POST /v1/vector_stores/vs_a/search HTTP/1.1");
}

#[rstest]
#[case::key(r#""api_key":"sk-caller""#)]
#[case::user_config(r#""user_config":{}"#)]
#[case::timeout(r#""timeout":30"#)]
#[tokio::test]
async fn explicit_values_skip_override(#[case] setting: &str) {
    let (app, server) = provider("200 OK", RESULT);
    let payload = format!(
        r#"{{"query":"hello",{setting},"router_settings_override":{{"timeout":"invalid"}}}}"#
    );
    send(&app, post(SEARCH, &payload), StatusCode::OK).await;
    assert_eq!(
        finish(server).await.unwrap().line,
        "POST /v1/vector_stores/vs_a/search HTTP/1.1"
    );
}

#[tokio::test]
async fn registered_base_skips_override() {
    let answer = reply("200 OK", &[("content-type", "application/json")], RESULT);
    let server = serve(answer, Duration::ZERO).unwrap();
    let config = format!(
        "litellm_settings:\n  api_key: sk-provider\nvector_store_registry:\n  - vector_store_name: notes\n    litellm_params:\n      vector_store_id: vs_a\n      custom_llm_provider: openai\n      api_base: http://{}/registered",
        server.address
    );
    let app = gateway(&config, BTreeMap::new());
    let payload = r#"{"query":"hello","router_settings_override":{"timeout":"invalid"}}"#;
    send(&app, post(SEARCH, payload), StatusCode::OK).await;
    assert_eq!(
        finish(server).await.unwrap().line,
        "POST /registered/vector_stores/vs_a/search HTTP/1.1"
    );
}

#[tokio::test]
async fn named_search_hides_internal() {
    let answer = r#"{"object":"vector_store.search_results.page","search_query":"hello","data":[],
        "_hidden_params":{"additional_headers":{"x-search-region":"west"},"model_id":"model-1",
        "response_cost":0.25},"extension":{"count":3}}"#;
    let (app, server) = provider("200 OK", answer);
    let request = post(SEARCH, r#"{"model":"alias","query":"hello"}"#);
    let (headers, body) = send(&app, request, StatusCode::OK).await;
    assert!(body.get("_hidden_params").is_none());
    assert_eq!(headers.get("x-search-region").unwrap(), "west");
    assert_eq!(headers.get("x-litellm-model-id").unwrap(), "model-1");
    assert_eq!(headers.get("x-litellm-response-cost").unwrap(), "0.25");
    assert_eq!(
        body.pointer("/extension/count"),
        Some(&JsonValue::from(3_i64))
    );
    assert_eq!(
        finish(server).await.unwrap().line,
        "POST /v1/vector_stores/vs_a/search HTTP/1.1"
    );
}

#[rstest]
#[case::metadata("metadata")]
#[case::litellm_metadata("litellm_metadata")]
#[tokio::test]
async fn requested_guardrail_response(#[case] bucket: &str) {
    let (app, server) = provider("200 OK", RESULT);
    let payload =
        format!(r#"{{"query":"hello","{bucket}":{{"include_guardrail_response":true}}}}"#);
    let (_, body) = send(&app, post(SEARCH, &payload), StatusCode::OK).await;
    assert_eq!(
        body.get("guardrail_information"),
        Some(&JsonValue::Array(Vec::new()))
    );
    assert!(
        !finish(server)
            .await
            .unwrap()
            .body
            .contains("include_guardrail_response")
    );
}
