use std::collections::BTreeMap;
use std::time::Duration;

use crate::api::response_tail::{header_input, logging_view};
use crate::api::vector_search_routes::sdk::studio;
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::KeyHeaderView;
use crate::pre_call::step_port::PreCallOutput;
use axum::http::StatusCode;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::sections::studio_identity::DEFAULT_API_BASE;
use betterlite_http_fixture::error::FixtureError;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_openai::openai_base_config::Object;
use betterlite_redact::secret::Redactor;
use rstest::rstest;
use secrecy::ExposeSecret;

use super::{
    CREATE, RESULT, SEARCH, assert_error, finish, gateway, post, provider, reply, send, serve,
};

const MOCK_SEARCH: &str = r#"{"query":"hello","mock_testing_rate_limit_error":true}"#;

#[rstest]
#[case::startup("{}", "https://startup.example", Some("startup-google"))]
#[case::yaml_base(
    "{GEMINI_API_BASE: 'https://yaml.example'}",
    "https://yaml.example",
    Some("startup-google")
)]
#[case::google_first(
    "{GEMINI_API_KEY: yaml-gemini}",
    "https://startup.example",
    Some("startup-google")
)]
#[case::override_key(
    "{GOOGLE_API_KEY: yaml-google}",
    "https://startup.example",
    Some("yaml-google")
)]
#[case::empty_google(
    "{GOOGLE_API_KEY: '', GEMINI_API_BASE: ''}",
    DEFAULT_API_BASE,
    Some("startup-gemini")
)]
#[case::unset(
    "{GOOGLE_API_KEY: null, GEMINI_API_KEY: ''}",
    "https://startup.example",
    None
)]
fn studio_environment(#[case] values: &str, #[case] base: &str, #[case] key: Option<&str>) {
    let lookup = BTreeMap::from([
        (
            "GEMINI_API_BASE".to_owned(),
            "https://startup.example".to_owned(),
        ),
        ("GOOGLE_API_KEY".to_owned(), "startup-google".to_owned()),
        ("GEMINI_API_KEY".to_owned(), "startup-gemini".to_owned()),
    ]);
    let loader = ConfigLoader { lookup };
    let config = loader
        .load(&format!("environment_variables: {values}"))
        .unwrap();
    let settings = studio::settings(&config, &loader.lookup);
    assert_eq!(settings.api_base, base);
    assert_eq!(
        settings
            .environment_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        key
    );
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
    let answer = reply("200 OK", &[("content-type", "application/json")], RESULT);
    let server = serve(answer, Duration::ZERO).unwrap();
    let config = format!(
        "  allow_client_side_credentials: true\nlitellm_settings:\n  api_base: http://{}/v1\n  api_key: sk-provider",
        server.address
    );
    let app = gateway(&config, BTreeMap::new());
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

fn credential_request() -> PreCallOutput {
    let init = serde_json::from_str(
        r#"{"model":"vector-store","call_type":"avector_store_search",
        "start_time":"2026-01-01T00:00:00Z","litellm_call_id":"search-id","function_id":"search",
        "litellm_params":{"api_key":"sk-named-secret","litellm_credential_name":"stored-secret",
        "extra_headers":{"authorization":"Bearer sk-header-secret"},
        "metadata":{"deployment":"fallback","api_key":"sk-nested-secret"},
        "litellm_metadata":{"deployment":"primary","api_key":"sk-nested-secret"}}}"#,
    )
    .unwrap();
    let mut context = CorrelationContext::default();
    let logging = LoggingState::new(
        init,
        CorrelationSetup {
            context: &mut context,
            settings: CorrelationSettings::default(),
        },
        &Redactor::new(8).unwrap(),
        || "trace".to_owned(),
        || Duration::ZERO,
    )
    .unwrap();
    let data = serde_json::from_str(
        r#"{"api_key":"sk-inline-secret","litellm_credential_name":"stored-secret",
        "litellm_call_id":"search-id","query":"query-secret",
        "metadata":{"model_group":"notes","litellm-key-remaining-requests-notes":5,
        "litellm-key-remaining-tokens-notes":42,"applied_guardrails":["check"],
        "_pillar_response_headers_trusted":true,
        "pillar_response_headers":{"Authorization":"Bearer sk-pillar-secret","X-PiLLar-Region":"west"},
        "api_key":"sk-metadata-secret","routing_decision":{"classifier_cost":0.25,"api_key":"sk-route-secret"}},
        "litellm_metadata":{"model_info":{"id":"vs-id","api_key":"sk-model-secret"},
        "applied_policies":["policy"],"user_api_key":"sk-user-secret"}}"#,
    )
    .unwrap();
    PreCallOutput { data, logging }
}

#[test]
fn header_views_omit_credentials() {
    let prepared = credential_request();
    let (log, fields) = logging_view(&prepared).unwrap();
    assert!(!format!("{log:?}").contains("secret"));
    let mut input = header_input(
        KeyHeaderView::default(),
        None,
        &Object::new(),
        &fields,
        None,
    );
    input.logging = Some(log);
    assert!(!format!("{input:?}").contains("secret"));
    let headers = custom_headers(&input, DetailedTiming::default());
    assert_eq!(headers.get("x-litellm-call-id").unwrap(), "search-id");
    assert_eq!(headers.get("x-litellm-model-id").unwrap(), "vs-id");
    assert_eq!(headers.get("x-litellm-model-name").unwrap(), "primary");
    assert_eq!(
        headers
            .get("x-litellm-key-remaining-requests-notes")
            .unwrap(),
        "5"
    );
    assert_eq!(
        headers.get("x-litellm-key-remaining-tokens-notes").unwrap(),
        "42"
    );
    assert_eq!(headers.get("x-litellm-classifier-cost").unwrap(), "0.25");
    assert_eq!(
        headers.get("x-litellm-applied-guardrails").unwrap(),
        "check"
    );
    assert_eq!(headers.get("x-litellm-applied-policies").unwrap(), "policy");
    assert_eq!(headers.get("x-pillar-region").unwrap(), "west");
    assert!(!headers.contains_key("authorization"));
}

#[rstest]
#[case::absent("", Some("true"))]
#[case::empty(r#","pillar_response_headers":{}"#, None)]
#[case::filtered(
    r#","pillar_response_headers":{"Authorization":"Bearer ignored"}"#,
    None
)]
#[case::null(r#","pillar_response_headers":null"#, Some("true"))]
fn pillar_flag_fallback(#[case] suffix: &str, #[case] expected: Option<&str>) {
    let mut prepared = credential_request();
    prepared.data = serde_json::from_str(&format!(
        r#"{{"litellm_metadata":{{"_pillar_response_headers_trusted":true,"pillar_flagged":true{suffix}}}}}"#
    )).unwrap();
    let (_, fields) = logging_view(&prepared).unwrap();
    let input = header_input(
        KeyHeaderView::default(),
        None,
        &Object::new(),
        &fields,
        None,
    );
    let headers = custom_headers(&input, DetailedTiming::default());
    assert_eq!(
        headers
            .get("x-pillar-flagged")
            .map(|value| value.to_str().unwrap()),
        expected
    );
}
