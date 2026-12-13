use std::collections::BTreeMap;
use std::time::Duration;

use axum::http::{HeaderMap, HeaderValue, Request, StatusCode};
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::error::FixtureError;
use rstest::rstest;
use tokio::task::JoinSet;

use super::{
    CREATE, ConfigLoader, RESULT, SEARCH, assert_error, context, empty_config, gateway, post,
    provider, reply, send, serve,
};
use crate::api::vector_search_routes::processing::backend;

const MOCK_SEARCH: &str = r#"{"query":"hello","mock_testing_rate_limit_error":true}"#;

#[rstest]
#[case::spoofed(r#"{"client_side_timeout":true}"#, None)]
#[case::null(r#"{"timeout":null}"#, None)]
#[case::timeout(r#"{"timeout":1}"#, Some(true))]
#[case::request_timeout(r#"{"request_timeout":0}"#, Some(true))]
#[case::stream_timeout(r#"{"stream_timeout":2}"#, Some(true))]
fn client_timeout_marker(#[case] payload: &str, #[case] expected: Option<bool>) {
    let caller = context(r#"{"user_id":"user-1"}"#);
    let key = caller.principal.source_key.0.as_ref().unwrap();
    let mut data = serde_json::from_str(payload).unwrap();
    backend::apply(&empty_config(), key, &HeaderMap::new(), &mut data).unwrap();
    assert_eq!(
        data.get("client_side_timeout").and_then(JsonValue::as_bool),
        expected
    );
}

#[test]
fn backend_header_projection() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  forward_client_headers_to_llm_api: true\n  forward_openai_org_id: true\n  forward_llm_provider_auth_headers: true\nlitellm_settings:\n  add_user_information_to_llm_headers: true")
    .unwrap();
    let caller = context(r#"{"user_id":"user-1"}"#);
    let key = caller.principal.source_key.0.as_ref().unwrap();
    let request = Request::post(SEARCH)
        .header("authorization", "Bearer sk-master")
        .header("x-api-key", "sk-provider")
        .header("x-litellm-timeout", "30")
        .header("x-litellm-stream-timeout", "7")
        .header("x-litellm-num-retries", "2")
        .header("x-litellm-keepalive-seconds", "5")
        .header("openai-organization", "org-1")
        .body(())
        .unwrap();
    let mut data = serde_json::from_str(r#"{"timeout":1}"#).unwrap();
    backend::apply(&config, key, request.headers(), &mut data).unwrap();
    assert_eq!(data.get("timeout").unwrap(), &JsonValue::from(30.0_f64));
    assert_eq!(data.get("stream_timeout").unwrap().as_f64(), Some(7.0_f64));
    assert_eq!(
        data.get("keepalive_seconds").unwrap().as_f64(),
        Some(5.0_f64)
    );
    assert_eq!(data.get("num_retries").unwrap(), &JsonValue::from(2_i64));
    assert_eq!(
        data.get("client_side_timeout"),
        Some(&JsonValue::Bool(true))
    );
    assert_eq!(data.get("organization").unwrap(), "org-1");
    let headers = data.get("headers").unwrap();
    assert_eq!(headers.get("x-api-key").unwrap(), "sk-provider");
    assert_eq!(
        headers.get("x-litellm-user_api_key_user_id").unwrap(),
        "user-1"
    );
    assert!(headers.get("authorization").is_none());
}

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
    assert!(matches!(server.finish(), Err(FixtureError::NoRequest)));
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
    let wire = server.finish().unwrap();
    assert_eq!(wire.line, "POST /v1/vector_stores/vs_a/search HTTP/1.1");
    assert!(!wire.body.contains("mock_testing_rate_limit_error"));
}

#[rstest]
#[case::override_only(None, StatusCode::REQUEST_TIMEOUT)]
#[case::header_wins(Some("30"), StatusCode::OK)]
#[tokio::test]
async fn override_limits_slow_search(#[case] timeout: Option<&str>, #[case] expected: StatusCode) {
    let answer = reply("200 OK", &[("content-type", "application/json")], RESULT);
    let server = serve(answer, Duration::from_secs(2)).unwrap();
    let config = format!(
        "litellm_settings:\n  api_base: http://{}/v1\n  api_key: sk-provider",
        server.address
    );
    let app = gateway(&config, BTreeMap::new());
    let payload = r#"{"query":"hello","router_settings_override":{"timeout":1}}"#;
    let mut request = post(SEARCH, payload);
    if let Some(seconds) = timeout {
        request
            .headers_mut()
            .insert("x-litellm-timeout", HeaderValue::from_str(seconds).unwrap());
    }
    send(&app, request, expected).await;
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || server.finish());
    let wire = tasks.join_next().await.unwrap().unwrap().unwrap();
    assert_eq!(wire.line, "POST /v1/vector_stores/vs_a/search HTTP/1.1");
}

#[rstest]
#[case::timeout("x-litellm-timeout")]
#[case::stream("x-litellm-stream-timeout")]
#[case::retries("x-litellm-num-retries")]
#[case::keepalive("x-litellm-keepalive-seconds")]
#[tokio::test]
async fn invalid_backend_header(#[case] name: &'static str) {
    let (app, server) = provider("200 OK", RESULT);
    let mut request = post(SEARCH, r#"{"query":"hello"}"#);
    request
        .headers_mut()
        .insert(name, HeaderValue::from_static("invalid"));
    let (_, body) = send(&app, request, StatusCode::BAD_REQUEST).await;
    assert_error(&body, "invalid_request_error", "400", &JsonValue::Null);
    assert!(
        body.pointer("/error/message")
            .unwrap()
            .as_str()
            .unwrap()
            .contains(name)
    );
    assert!(matches!(server.finish(), Err(FixtureError::NoRequest)));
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
        server.finish().unwrap().line,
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
        server.finish().unwrap().line,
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
        server.finish().unwrap().line,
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
        !server
            .finish()
            .unwrap()
            .body
            .contains("include_guardrail_response")
    );
}
