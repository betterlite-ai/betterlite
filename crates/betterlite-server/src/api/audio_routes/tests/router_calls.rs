use std::str;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as Captured;
use betterlite_http_fixture::server::{Serving, serve_each};
use futures_util::future::join;
use rstest::rstest;
use rust_decimal::Decimal;
use tokio::io::AsyncWriteExt as _;
use tokio::net::TcpListener;
use tokio::time::timeout;
use tower::ServiceExt as _;

use super::provider_fixture::{configured_server, routed_state};
use super::provider_reads::AUDIO;
use super::router_overrides::SpeechRequest;
use super::support::{
    Part, SPEECH_BODY, authenticated_request, body_bytes, body_json, config_with, key_caller,
    multipart, post, receive, speech_tls, speech_tunnel, transcription_form,
};
use crate::api::audio_routes::production::upstream::{Upstream, serve};
use crate::api::audio_routes::router as audio_router;
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_completion::tests::install_router;
use crate::proxy_router::handle::RouterHandle;
use crate::route_read_through::ModelReadThrough;
use crate::routes::tests::{router, state_for};
use crate::state::ServerState;

const SPEECH: &str = "/v1/audio/speech";
const TRANSCRIPT: &str = "/audio/transcriptions";
const AUTH: Option<&str> = Some("Bearer sk-test");
const JSON: [(&str, &str); 1] = [("content-type", "application/json")];
const RETRIES: &str = "x-litellm-attempted-retries";
const COST: &str = "x-litellm-response-cost";

pub(super) fn app(base: &str, settings: &str) -> (Arc<ServerState>, Router) {
    let source = format!(
        "general_settings: {{master_key: sk-test}}
router_settings: {{retry_after: 0, {settings}}}
model_list:
  - model_name: tts
    model_info: {{id: spoken}}
    litellm_params: {{model: openai/tts-1, api_key: key, api_base: '{base}'}}
  - model_name: backup
    model_info: {{id: spare}}
    litellm_params: {{model: openai/tts-1-hd, api_key: key, api_base: '{base}'}}
  - model_name: whisper
    model_info: {{id: heard}}
    litellm_params: {{model: openai/whisper-1, api_key: key, api_base: '{base}'}}
  - model_name: token-billed
    model_info: {{id: alternate}}
    litellm_params: {{model: openai/gpt-4o-transcribe, api_key: key, api_base: '{base}'}}"
    );
    let state = state_for(&config_with(&source, &[]));
    assert!(install_router(&state, false));
    let routes = router(Arc::clone(&state), Router::new(), Router::new());
    (state, routes)
}

pub(super) fn price(response: &Response) -> Decimal {
    let value = response.headers()[COST].to_str().unwrap();
    value
        .parse()
        .or_else(|_| Decimal::from_scientific(value))
        .unwrap()
}

fn assert_released(state: &Arc<ServerState>, response: &Response) {
    let calls = router_calls(state).unwrap();
    let id = response.headers()["x-litellm-call-id"].to_str().unwrap();
    assert_eq!(id, "auth-call");
    assert!(calls.audio.handoff.is_empty());
}

fn unavailable() -> Vec<u8> {
    reply(
        "500 Internal Server Error",
        &JSON,
        r#"{"error":{"message":"retry"}}"#,
    )
}

#[tokio::test]
async fn router_speech_retry() {
    let upstream = serve_each(vec![
        unavailable(),
        reply("200 OK", &[("content-type", "audio/wav")], "RIFF-answer"),
    ])
    .unwrap();
    let (_state, routes) = app(&format!("http://{}/v1", upstream.address), "num_retries: 1");
    let response = routes
        .oneshot(authenticated_request(SPEECH, AUTH))
        .await
        .unwrap();
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.len(), 2);
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[RETRIES], "1");
    assert_eq!(response.headers()["x-litellm-model-id"], "spoken");
    assert_eq!(response.headers()["content-type"], "audio/wav");
    assert_eq!(price(&response), Decimal::new(75, 6));
    assert_eq!(body_bytes(response).await, b"RIFF-answer");
}

#[tokio::test]
async fn router_transcription_retry() {
    let transcript = r#"{"text":"hello","duration":10}"#;
    let upstream = serve_each(vec![unavailable(), reply("200 OK", &JSON, transcript)]).unwrap();
    let (state, routes) = app(&format!("http://{}/v1", upstream.address), "num_retries: 1");
    let response = routes
        .oneshot(authenticated_request(TRANSCRIPT, AUTH))
        .await
        .unwrap();
    let requests = upstream.finish().unwrap();
    let [first, second] = requests.as_slice() else {
        panic!("expected exactly two uploads");
    };
    assert!(first.body.contains("\r\n\r\nRIFF-wav\r\n"));
    assert!(second.body.contains("\r\n\r\nRIFF-wav\r\n"));
    assert!(second.body.contains("whisper-1"));
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[RETRIES], "1");
    assert_eq!(response.headers()["x-litellm-model-id"], "heard");
    assert_eq!(price(&response), Decimal::new(1, 3));
    assert_released(&state, &response);
    let body = body_json(response).await;
    assert_eq!(body["text"], "hello");
    assert!(body.get("_hidden_params").is_none());
}

#[tokio::test]
async fn router_upload_failure() {
    let upstream = serve_each(vec![reply(
        "400 Bad Request",
        &[
            ("x-ratelimit-remaining-tokens", "8"),
            ("x-request-id", "failed-upload"),
        ],
        r#"{"error":{"type":"invalid_request_error","param":"file","message":"bad"}}"#,
    )])
    .unwrap();
    let (state, routes) = app(&format!("http://{}/v1", upstream.address), "num_retries: 0");
    let response = routes
        .oneshot(authenticated_request(TRANSCRIPT, AUTH))
        .await
        .unwrap();
    assert_eq!(upstream.finish().unwrap().len(), 1);
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response.headers()["llm_provider-x-request-id"],
        "failed-upload"
    );
    assert_eq!(response.headers()["x-ratelimit-remaining-tokens"], "8");
    assert_released(&state, &response);
    let body = body_json(response).await;
    assert_eq!(body["error"]["param"], "file");
    assert_eq!(body["error"]["type"], "invalid_request_error");
}

#[tokio::test]
async fn router_speech_cooldown() {
    let upstream = serve_each(vec![reply(
        "401 Unauthorized",
        &[("x-request-id", "denied")],
        "{}",
    )])
    .unwrap();
    let (state, routes) = app(
        &format!("http://{}/v1", upstream.address),
        "num_retries: 0, cooldown_time: 30.0",
    );
    let rejected = routes
        .clone()
        .oneshot(authenticated_request(SPEECH, AUTH))
        .await
        .unwrap();
    assert_eq!(rejected.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(rejected.headers()["llm_provider-x-request-id"], "denied");
    assert_eq!(upstream.finish().unwrap().len(), 1);
    let response = routes
        .oneshot(authenticated_request(SPEECH, AUTH))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(!response.headers().contains_key("retry-after"));
    assert_released(&state, &response);
    let body = body_json(response).await;
    assert_eq!(body["error"]["type"], "all_deployments_in_cooldown");
    assert_eq!(body["error"]["code"], "429");
    assert_eq!(body["error"]["param"], "None");
}

#[rstest]
#[case::group(unavailable(), "fallbacks: [{tts: [backup]}]", "alloy")]
#[case::parameters(
    unavailable(),
    "fallbacks: [{tts: [{model: backup, voice: echo}]}]",
    "echo"
)]
#[case::policy(
    reply("400 Bad Request", &JSON, r#"{"error":{"message":"blocked","type":"invalid_request_error","code":"content_policy_violation"}}"#),
    "content_policy_fallbacks: [{tts: [backup]}]", "alloy"
)]
#[tokio::test]
async fn router_speech_fallback(#[case] first: Vec<u8>, #[case] rule: &str, #[case] voice: &str) {
    let upstream = serve_each(vec![
        first,
        reply("200 OK", &[("content-type", "audio/mpeg")], "backup"),
    ])
    .unwrap();
    let (_state, routes) = app(
        &format!("http://{}/v1", upstream.address),
        &format!("num_retries: 0, {rule}"),
    );
    let response = routes
        .oneshot(authenticated_request(SPEECH, AUTH))
        .await
        .unwrap();
    let requests = upstream.finish().unwrap();
    assert!(requests[0].body.contains("alloy"));
    assert!(requests[1].body.contains(voice));
    assert!(requests[1].body.contains("tts-1-hd"));
    assert_eq!(response.headers()["x-litellm-attempted-fallbacks"], "1");
    assert_eq!(response.headers()["x-litellm-model-id"], "spare");
    assert_eq!(body_bytes(response).await, b"backup");
}

#[tokio::test]
async fn router_upload_fallback() {
    let transcript = r#"{"text":"answer","usage":{"type":"tokens","input_tokens":120,"output_tokens":10,"total_tokens":130,"input_token_details":{"audio_tokens":100,"text_tokens":20}}}"#;
    let upstream = serve_each(vec![unavailable(), reply("200 OK", &JSON, transcript)]).unwrap();
    let (_state, routes) = app(
        &format!("http://{}/v1", upstream.address),
        "num_retries: 0, fallbacks: [{whisper: [token-billed]}]",
    );
    let clip = one_second_wav();
    let response = routes.oneshot(upload(&clip)).await.unwrap();
    let requests = upstream.finish().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].body.contains("whisper-1"));
    assert!(requests[1].body.contains("gpt-4o-transcribe"));
    let wave = str::from_utf8(&clip).unwrap();
    assert!(requests.iter().all(|sent| sent.body.contains(wave)));
    assert_eq!(response.headers()["x-litellm-attempted-fallbacks"], "1");
    assert_eq!(response.headers()["x-litellm-model-id"], "alternate");
    assert_eq!(price(&response), Decimal::new(4, 4));
    assert_eq!(body_json(response).await["text"], "answer");
}

async fn rejected_request(request: Request<Body>) -> JsonValue {
    let (state, routes) = app("http://127.0.0.1:1/v1", "num_retries: 0");
    let response = routes.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_released(&state, &response);
    body_json(response).await
}

#[tokio::test]
async fn router_unknown_speech_model() {
    let mut request = authenticated_request(SPEECH, AUTH);
    *request.body_mut() = Body::from(r#"{"model":"unlisted","input":"hello","voice":"alloy"}"#);
    let body = rejected_request(request).await;
    assert!(body.get("error").is_none());
    assert!(
        body["detail"]["error"]
            .as_str()
            .unwrap()
            .contains("unlisted")
    );
}

#[tokio::test]
async fn router_unknown_transcription_model() {
    let mut request = authenticated_request(TRANSCRIPT, AUTH);
    let (_, form) = transcription_form("unlisted");
    *request.body_mut() = Body::from(form);
    let body = rejected_request(request).await;
    assert!(body.get("detail").is_none());
    assert_eq!(body["error"]["code"], "400");
    assert_eq!(body["error"]["type"], "None");
    assert_eq!(body["error"]["param"], "None");
}

struct Registry {
    handle: Arc<RouterHandle>,
    config: Config,
}

#[async_trait]
impl ModelReadThrough for Registry {
    async fn attempt_model(&self, name: &str) -> bool {
        assert_eq!(name, "tts");
        self.handle
            .install_from_config(&self.config, false, RouterConstruction::default())
            .unwrap()
    }
}

#[tokio::test]
async fn router_reads_late_speech() {
    let upstream = serve_each(vec![reply(
        "200 OK",
        &[("content-type", "audio/mpeg")],
        "ID3",
    )])
    .unwrap();
    let mut state = state_for(&config_with("general_settings: {master_key: sk-test}", &[]));
    let source = format!(
        "model_list:
  - model_name: tts
    model_info: {{id: late}}
    litellm_params: {{model: openai/tts-1, api_key: new-key, api_base: 'http://{}/v1'}}",
        upstream.address
    );
    let registry = Registry {
        handle: Arc::clone(&state.shared.router),
        config: config_with(&source, &[]),
    };
    Arc::get_mut(&mut state)
        .unwrap()
        .model_read_through
        .read_through = Some(Arc::new(registry));
    let routes = router(state, Router::new(), Router::new());
    let response = routes
        .oneshot(authenticated_request(SPEECH, AUTH))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let requests = upstream.finish().unwrap();
    assert!(
        requests[0]
            .head
            .to_ascii_lowercase()
            .contains("bearer new-key")
    );
    assert_eq!(response.headers()["x-litellm-model-id"], "late");
    assert_eq!(body_bytes(response).await, b"ID3");
}

#[tokio::test]
async fn router_speech_specific() {
    let upstream = serve_each(vec![reply(
        "200 OK",
        &[("content-type", "audio/mpeg")],
        "HD",
    )])
    .unwrap();
    let (_state, routes) = app(&format!("http://{}/v1", upstream.address), "num_retries: 0");
    let mut request = authenticated_request("/audio/speech", AUTH);
    *request.body_mut() =
        Body::from(r#"{"model":"openai/tts-1-hd","input":"hello","voice":"alloy"}"#);
    let response = routes.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let sent = upstream.finish().unwrap();
    assert!(sent[0].body.contains("tts-1-hd"));
    assert_eq!(response.headers()["x-litellm-model-id"], "spare");
    assert_eq!(body_bytes(response).await, b"HD");
}

#[tokio::test]
async fn router_direct_voice_validation() {
    let config = config_with("general_settings: {master_key: sk-test}", &[]);
    let mut state = state_for(&config);
    let registry = Registry {
        handle: Arc::clone(&state.shared.router),
        config,
    };
    Arc::get_mut(&mut state)
        .unwrap()
        .model_read_through
        .read_through = Some(Arc::new(registry));
    let routes = router(Arc::clone(&state), Router::new(), Router::new());
    let mut request = authenticated_request(SPEECH, AUTH);
    *request.body_mut() = Body::from(
        r#"{"model":"openai/tts-1","api_key":"test-key","input":"hello","voice":{"id":"unsupported"}}"#,
    );
    let response = routes.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_released(&state, &response);
    let body = body_json(response).await;
    assert_eq!(body["error"]["message"], "the speech request has no voice");
}

#[tokio::test]
async fn router_keeps_trusted_target() {
    let upstream = serve_each(vec![reply(
        "200 OK",
        &[("content-type", "audio/mpeg")],
        "ID3",
    )])
    .unwrap();
    let (state, routes) = app(&format!("http://{}/v1", upstream.address), "num_retries: 0");
    let mut request = authenticated_request(SPEECH, AUTH);
    *request.body_mut() = Body::from(
        r#"{"model":"tts","input":"hello","voice":"alloy","model_info":{"id":"spare"},"api_base":"http://127.0.0.1:1/v1","_betterlite_startup_index":1,"litellm_call_id":"spoofed"}"#,
    );
    let response = routes.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let requests = upstream.finish().unwrap();
    assert!(requests[0].body.contains("\"tts-1\""));
    assert_eq!(response.headers()["x-litellm-model-id"], "spoken");
    assert_released(&state, &response);
    assert_eq!(body_bytes(response).await, b"ID3");
}

#[rstest]
#[case::restricted(
    "enforce_fallback_model_access: true, enforce_fallback_budget: false",
    r#"{"token":"sk-narrow","models":["tts"]}"#
)]
#[case::exhausted(
    "enforce_fallback_model_access: false, enforce_fallback_budget: true",
    r#"{"token":"sk-spent","models":["tts","backup"],"max_budget":50.0,"spend":100.0}"#
)]
#[tokio::test]
async fn router_refuses_fallback(#[case] policy: &str, #[case] fields: &str) {
    let primary = serve_each(vec![unavailable()]).unwrap();
    let backup = serve_each(vec![reply("200 OK", &[], "private")]).unwrap();
    let source = format!(
        "general_settings: {{{policy}}}
router_settings: {{num_retries: 0, fallbacks: [{{tts: [backup]}}]}}
model_list:
  - model_name: tts
    litellm_params: {{model: openai/tts-1, api_key: key, api_base: 'http://{}/v1'}}
  - model_name: backup
    litellm_params: {{model: openai/tts-1-hd, api_key: key, api_base: 'http://{}/v1'}}",
        primary.address, backup.address
    );
    let state = routed_state(config_with(&source, &[]), None);
    let response = post(
        state,
        SPEECH,
        &JSON,
        Some(key_caller(fields)),
        Body::from(SPEECH_BODY),
    )
    .await;
    assert_eq!(primary.finish().unwrap().len(), 1);
    assert!(matches!(backup.finish(), Err(FixtureError::NoRequest)));
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[rstest]
#[case::speech(SPEECH, "tts", "openai/tts-1")]
#[case::transcription(TRANSCRIPT, "whisper", "openai/whisper-1")]
#[tokio::test]
async fn router_blocked_group(#[case] path: &str, #[case] group: &str, #[case] model: &str) {
    let source = format!(
        "model_list:
  - model_name: {group}
    model_info: {{blocked: true}}
    litellm_params: {{model: {model}, api_key: key, api_base: 'http://127.0.0.1:1/v1'}}"
    );
    let state = routed_state(config_with(&source, &[]), None);
    let response = audio_router(state)
        .oneshot(authenticated_request(path, None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(response.headers()["x-litellm-call-id"], "auth-call");
    let body = body_json(response).await;
    assert_eq!(body["error"].get("type"), Some(&JsonValue::Null));
    assert_eq!(body["error"].get("param"), Some(&JsonValue::Null));
}

#[tokio::test]
async fn router_disabled_mock_detail() {
    let mut request = authenticated_request(SPEECH, AUTH);
    *request.body_mut() =
        Body::from(r#"{"model":"tts","input":"hello","voice":"alloy","mock_timeout":true}"#);
    let body = rejected_request(request).await;
    let detail = body["detail"]["error"].as_str().unwrap();
    assert!(
        detail.starts_with("Mock testing request params are disabled on this proxy: mock_timeout.")
    );
    assert!(detail.contains("dangerously_allow_mock_testing_request_params"));
}

#[rstest]
#[case::speech_server(SPEECH, "500 Internal Server Error", "internal_server_error")]
#[case::speech_limit(SPEECH, "429 Too Many Requests", "throttling_error")]
#[case::upload_server(TRANSCRIPT, "500 Internal Server Error", "internal_server_error")]
#[case::upload_limit(TRANSCRIPT, "429 Too Many Requests", "throttling_error")]
#[tokio::test]
async fn router_retry_policy(#[case] path: &str, #[case] line: &str, #[case] expected: &str) {
    let upstream = serve_each(vec![
        reply(
            line,
            &JSON,
            r#"{"error":{"message":"failed","type":"server_error"}}"#,
        ),
        reply("200 OK", &JSON, r#"{"text":"next call"}"#),
    ])
    .unwrap();
    let (state, routes) = app(
        &format!("http://{}/v1", upstream.address),
        "num_retries: 1, disable_cooldowns: true, retry_policy: {InternalServerErrorRetries: 0, RateLimitErrorRetries: 0}",
    );
    let response = routes
        .clone()
        .oneshot(authenticated_request(path, AUTH))
        .await
        .unwrap();
    assert_eq!(
        response.status().as_str(),
        line.split_whitespace().next().unwrap()
    );
    assert_released(&state, &response);
    let body = body_json(response).await;
    assert_eq!(body["error"]["type"], expected);
    assert_eq!(body["error"].get("param"), Some(&JsonValue::Null));
    let fresh = routes
        .oneshot(authenticated_request(path, AUTH))
        .await
        .unwrap();
    assert_eq!(fresh.status(), StatusCode::OK);
    assert_eq!(upstream.finish().unwrap().len(), 2);
}

#[tokio::test]
async fn router_overlapping_call_ids() {
    let first = serve_each(vec![reply("200 OK", &[], "first")]).unwrap();
    let second = serve_each(vec![reply("200 OK", &[], "second")]).unwrap();
    let source = format!(
        "general_settings: {{master_key: sk-test}}
model_list:
  - model_name: tts
    litellm_params: {{model: openai/tts-1, api_key: key, api_base: 'http://{}/v1'}}
  - model_name: other
    litellm_params: {{model: openai/tts-1-hd, api_key: key, api_base: 'http://{}/v1'}}",
        first.address, second.address
    );
    let state = state_for(&config_with(&source, &[]));
    assert!(install_router(&state, false));
    let routes = router(Arc::clone(&state), Router::new(), Router::new());
    let mut other = authenticated_request(SPEECH, AUTH);
    *other.body_mut() = Body::from(r#"{"model":"other","input":"second","voice":"echo"}"#);
    let (one, two) = join(
        routes.clone().oneshot(authenticated_request(SPEECH, AUTH)),
        routes.oneshot(other),
    )
    .await;
    let left = one.unwrap();
    let right = two.unwrap();
    assert_eq!(left.status(), StatusCode::OK);
    assert_eq!(right.status(), StatusCode::OK);
    assert_released(&state, &left);
    assert_released(&state, &right);
    assert_eq!(body_bytes(left).await, b"first");
    assert_eq!(body_bytes(right).await, b"second");
    assert!(first.finish().unwrap()[0].body.contains("alloy"));
    assert!(second.finish().unwrap()[0].body.contains("echo"));
}

fn limited_provider() -> Serving<Vec<Captured>> {
    serve_each(vec![reply(
        "429 Too Many Requests",
        &[
            ("x-request-id", "limited"),
            ("x-ratelimit-remaining-requests", "0"),
            ("retry-after", "120"),
        ],
        r#"{"message":"slow down"}"#,
    )])
    .unwrap()
}

#[rstest]
#[case::xai(TRANSCRIPT, "xai/grok-stt", ", extra_body: {diarize: true}")]
#[case::deepgram(TRANSCRIPT, "deepgram/nova-2", "")]
#[case::mistral(TRANSCRIPT, "mistral/voxtral-mini-latest", "")]
#[case::voxtral(SPEECH, "mistral/voxtral-mini-tts-2603", "")]
#[tokio::test]
async fn router_native_cooldown(#[case] path: &str, #[case] model: &str, #[case] fields: &str) {
    let upstream = limited_provider();
    let group = if path == SPEECH { "tts" } else { "whisper" };
    let source = format!(
        "general_settings: {{master_key: sk-test}}
router_settings: {{num_retries: 0, allowed_fails: 0, cooldown_time: 5.0}}
model_list:
  - model_name: {group}
    model_info: {{id: native}}
    litellm_params: {{model: {model}, api_key: key, api_base: 'http://{}'{fields}}}",
        upstream.address
    );
    let state = state_for(&config_with(&source, &[]));
    assert!(install_router(&state, false));
    let routes = router(Arc::clone(&state), Router::new(), Router::new());
    let response = routes
        .oneshot(authenticated_request(path, AUTH))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers()["llm_provider-x-request-id"], "limited");
    assert_eq!(response.headers()["x-ratelimit-remaining-requests"], "0");
    let body = body_json(response).await;
    assert_eq!(body["error"]["type"], "throttling_error");
    assert!(body["error"]["param"].is_null());
    let runtime = state.token_limits.as_ref().unwrap();
    let delay = runtime
        .cooldowns
        .local_min_cooldown(&["native".to_owned()])
        .unwrap();
    assert_eq!(delay.to_bits(), 120.0_f64.to_bits());
    let sent = upstream.finish().unwrap();
    if !fields.is_empty() {
        assert!(sent[0].body.contains("name=\"diarize\"\r\n\r\ntrue"));
        assert!(!sent[0].body.contains("_betterlite_"));
    }
}

#[rstest]
#[case::bad_request("400 Bad Request", 400, None)]
#[case::server_error("500 Internal Server Error", 500, Some("internal_server_error"))]
#[tokio::test]
async fn router_native_failure_fields(
    #[case] status: &str,
    #[case] code: u16,
    #[case] kind: Option<&str>,
) {
    let upstream = serve_each(vec![reply(status, &[], r#"{"message":"broken"}"#)]).unwrap();
    let source = format!(
        "general_settings: {{master_key: sk-test}}
router_settings: {{num_retries: 0}}
model_list:
  - model_name: tts
    litellm_params: {{model: mistral/voxtral-mini-tts-2603, api_key: key, api_base: 'http://{}'}}",
        upstream.address
    );
    let state = state_for(&config_with(&source, &[]));
    assert!(install_router(&state, false));
    let routes = router(state, Router::new(), Router::new());
    let request = authenticated_request(SPEECH, AUTH);
    let response = routes.oneshot(request).await.unwrap();
    assert_eq!(response.status().as_u16(), code);
    let body = body_json(response).await;
    assert_eq!(body["error"]["type"].as_str(), kind);
    assert!(body["error"]["param"].is_null());
}

fn one_second_wav() -> Vec<u8> {
    // Mono 8-bit PCM at 1024 Hz, with 1024 samples.
    let mut clip = b"RIFF\x24\x04\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\0\x04\0\0\0\x04\0\0\x01\0\x08\0data\0\x04\0\0".to_vec();
    clip.extend([0_u8; 1024]);
    clip
}

#[rstest]
#[case::no_duration(r#"{"text":"one second"}"#, 1, None)]
#[case::zero_tokens(
    r#"{"text":"one second","usage":{"type":"tokens","input_tokens":0,"output_tokens":0,"total_tokens":0,"input_token_details":{"audio_tokens":0,"text_tokens":0}}}"#,
    1,
    None
)]
#[case::rounded(
    r#"{"text":"one second","usage":{"type":"duration","seconds":2}}"#,
    1,
    None
)]
#[case::reported_zero(r#"{"text":"one second","duration":0}"#, 0, Some(0))]
#[case::reported(
    r#"{"text":"one second","duration":3,"usage":{"type":"duration","seconds":2}}"#,
    3,
    Some(3)
)]
#[tokio::test]
async fn router_measures_wav(
    #[case] transcript: &str,
    #[case] seconds: i64,
    #[case] reported: Option<u64>,
) {
    let upstream = serve_each(vec![reply("200 OK", &JSON, transcript)]).unwrap();
    let (_state, routes) = app(&format!("http://{}/v1", upstream.address), "num_retries: 0");
    let response = routes.oneshot(upload(&one_second_wav())).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(price(&response), Decimal::new(seconds, 4));
    let body = body_json(response).await;
    assert_eq!(body["text"], "one second");
    assert_eq!(body.get("duration").and_then(JsonValue::as_u64), reported);
    assert!(body.get("_hidden_params").is_none());
    assert_eq!(upstream.finish().unwrap().len(), 1);
}

#[tokio::test]
async fn router_unreadable_duration() {
    let transcript = r#"{"text":"hello","usage":{"type":"duration","seconds":10}}"#;
    let upstream = serve_each(vec![reply("200 OK", &JSON, transcript)]).unwrap();
    let (_state, routes) = app(&format!("http://{}/v1", upstream.address), "num_retries: 0");
    let response = routes.oneshot(upload(b"RIFF-wav")).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(price(&response), Decimal::ZERO);
    let body = body_json(response).await;
    assert!(body.get("_hidden_params").is_none());
    assert!(body.get("duration").is_none());
    assert_eq!(upstream.finish().unwrap().len(), 1);
}

fn upload(clip: &[u8]) -> Request<Body> {
    let (_, form) = multipart(&[
        Part {
            name: "file",
            filename: Some("clip.wav"),
            content_type: Some("audio/wav"),
            value: clip,
        },
        Part {
            name: "model",
            filename: None,
            content_type: None,
            value: b"whisper",
        },
    ]);
    let mut request = authenticated_request(TRANSCRIPT, AUTH);
    *request.body_mut() = Body::from(form);
    request
}

#[tokio::test]
async fn router_overlapping_uploads() {
    let answer = reply("200 OK", &JSON, r#"{"text":"received"}"#);
    let upstream = serve_each(vec![answer.clone(), answer]).unwrap();
    let (state, routes) = app(&format!("http://{}/v1", upstream.address), "num_retries: 0");
    let (left, right) = join(
        routes.clone().oneshot(upload(b"RIFF-left")),
        routes.oneshot(upload(b"RIFF-right")),
    )
    .await;
    let first = left.unwrap();
    let second = right.unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(second.status(), StatusCode::OK);
    assert_released(&state, &first);
    assert_released(&state, &second);
    let captured = upstream.finish().unwrap();
    assert_eq!(captured.len(), 2);
    assert!(captured.iter().any(|sent| sent.body.contains("RIFF-left")));
    assert!(captured.iter().any(|sent| sent.body.contains("RIFF-right")));
}

#[tokio::test]
async fn router_xai_fallback_fields() {
    let upstream = serve_each(vec![
        unavailable(),
        reply("200 OK", &JSON, r#"{"text":"fallback"}"#),
    ])
    .unwrap();
    let base = upstream.address;
    let source = format!(
        "model_list:
  - model_name: whisper
    litellm_params: {{model: openai/whisper-1, api_key: key, api_base: 'http://{base}/v1'}}
  - model_name: backup
    litellm_params: {{model: xai/grok-stt, api_key: key, api_base: 'http://{base}/v1', extra_body: {{diarize: true, max_speakers: 2}}}}
router_settings: {{num_retries: 0, fallbacks: [{{whisper: [backup]}}]}}"
    );
    let state = routed_state(config_with(&source, &[]), None);
    let response = audio_router(state)
        .oneshot(authenticated_request(TRANSCRIPT, None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let sent = upstream.finish().unwrap();
    assert!(!sent[0].body.contains("diarize"));
    assert!(sent[1].line.starts_with("POST /v1/stt "));
    assert!(sent[1].body.contains("name=\"diarize\"\r\n\r\ntrue"));
    assert!(sent[1].body.contains("name=\"max_speakers\"\r\n\r\n2"));
    assert!(sent[1].body.contains("RIFF-wav"));
}

#[tokio::test]
async fn router_registry_provider_override() {
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let source = format!(
        "general_settings: {{master_key: sk-test}}
litellm_settings: {{ssl_verify: false, disable_aiohttp_transport: true, api_key: fallback}}
environment_variables: {{HTTPS_PROXY: 'http://{}'}}",
        proxy.local_addr().unwrap()
    );
    let mut server = configured_server(&config_with(&source, &[]), None);
    server.model_read_through.read_through = Some(Arc::new(Registry {
        handle: Arc::clone(&server.shared.router),
        config: config_with(
            "model_list:
  - model_name: tts
    model_info: {id: late}
    litellm_params: {model: tts-1, api_key: private-key, extra_headers: {X-Private: deployed}}",
            &[],
        ),
    }));
    let routes = router(Arc::new(server), Router::new(), Router::new());
    let mut request = authenticated_request(SPEECH, AUTH);
    *request.body_mut() =
        Body::from(r#"{"model":"tts","input":"hello","custom_llm_provider":"runwayml"}"#);
    let submit = Box::pin(async {
        let socket = speech_tunnel(&proxy, "api.dev.runwayml.com", true).await;
        let mut tls = speech_tls(b"http/1.1").accept(socket).await.unwrap();
        let sent = receive(&mut tls).await;
        assert!(sent.contains("authorization: Bearer fallback"));
        assert!(!sent.contains("private-key"));
        assert!(!sent.contains("x-private"));
        tls.write_all(&reply("400 Bad Request", &JSON, "{}"))
            .await
            .unwrap();
    });
    let (answer, ()) = timeout(
        Duration::from_secs(5),
        join(routes.oneshot(request), submit),
    )
    .await
    .unwrap();
    assert!(!answer.unwrap().status().is_success());
}

#[tokio::test]
async fn router_registry_shared_base() {
    let upstream = serve_each(vec![reply("200 OK", &JSON, AUDIO)]).unwrap();
    let mut server = configured_server(
        &config_with("general_settings: {master_key: sk-test}", &[]),
        None,
    );
    let source = format!(
        "model_list:
  - model_name: tts
    model_info: {{id: late}}
    litellm_params: {{model: tts-1, api_key: shared-key, api_base: 'http://{}', extra_headers: {{X-Project: late}}}}",
        upstream.address
    );
    server.model_read_through.read_through = Some(Arc::new(Registry {
        handle: Arc::clone(&server.shared.router),
        config: config_with(&source, &[]),
    }));
    let routes = router(Arc::new(server), Router::new(), Router::new());
    let mut request = authenticated_request(SPEECH, AUTH);
    *request.body_mut() =
        Body::from(r#"{"model":"tts","input":"hello","custom_llm_provider":"minimax"}"#);
    let response = routes.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-litellm-model-id"], "late");
    assert_eq!(body_bytes(response).await, b"ID3");
    let sent = upstream.finish().unwrap();
    assert_eq!(sent[0].line, "POST /v1/t2a_v2 HTTP/1.1");
    let headers = sent[0].head.to_ascii_lowercase();
    assert!(headers.contains("authorization: bearer shared-key"));
    assert!(headers.contains("x-project: late"));
}

#[tokio::test]
async fn router_soniox_job_headers() {
    let upstream = Upstream {
        calls: Arc::default(),
        status: StatusCode::OK,
        body: r#"{"tokens":[{"text":"hello"}]}"#,
        media: "application/json",
        location: None,
    };
    let (base, mut server) = serve(upstream.clone()).await;
    let source = format!(
        "model_list:
  - model_name: whisper
    litellm_params: {{model: soniox/soniox, api_key: managed, api_base: '{base}', extra_headers: {{X-Project: chosen}}}}"
    );
    let response = audio_router(routed_state(config_with(&source, &[]), None))
        .oneshot(authenticated_request(TRANSCRIPT, None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    server.shutdown().await;
    let sent = upstream.calls.lock().unwrap();
    let job = sent
        .iter()
        .find(|call| call.path == "/v1/transcriptions")
        .unwrap();
    assert_eq!(job.headers["authorization"], "Bearer managed");
    assert_eq!(job.headers["x-project"], "chosen");
    assert!(!str::from_utf8(&job.body).unwrap().contains("extra_headers"));
    drop(sent);
}

#[tokio::test]
async fn router_speech_fallback_credentials() {
    let upstream = serve_each(vec![unavailable(), reply("200 OK", &[], "second")]).unwrap();
    let (state, routes) = app(
        &format!("http://{}/v1", upstream.address),
        "num_retries: 0, fallbacks: [{tts: [{model: backup, api_key: replacement, extra_headers: {X-Source: backup}, voice: echo}]}]",
    );
    let mut request = authenticated_request(SPEECH, AUTH);
    *request.body_mut() = Body::from(
        r#"{"model":"tts","input":"hello","voice":"alloy","api_key":"caller","extra_headers":{"X-Source":"primary"}}"#,
    );
    let response = routes.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_released(&state, &response);
    let sent = upstream.finish().unwrap();
    let first = sent[0].head.to_ascii_lowercase();
    assert!(first.contains("authorization: bearer caller"));
    assert!(first.contains("x-source: primary"));
    let second = sent[1].head.to_ascii_lowercase();
    assert!(second.contains("authorization: bearer replacement"));
    assert!(second.contains("x-source: backup"));
    assert!(sent[1].body.contains("echo"));
}

#[rstest]
#[case::voxtral(
    "mistral/voxtral-mini-tts-2603",
    "",
    reply("200 OK", &JSON, r#"{"audio_data":"YWJj"}"#),
    "/v1/audio/speech",
    "authorization: bearer replacement"
)]
#[case::to_openai(
    "mistral/voxtral-mini-tts-2603",
    ", custom_llm_provider: openai",
    reply("200 OK", &[("content-type", "audio/mpeg")], "abc"),
    "/audio/speech",
    "authorization: bearer replacement"
)]
#[case::to_voxtral(
    "tts-1",
    ", custom_llm_provider: mistral",
    reply("200 OK", &JSON, r#"{"audio_data":"YWJj"}"#),
    "/v1/audio/speech",
    "authorization: bearer replacement"
)]
#[case::elevenlabs(
    "tts-1",
    ", custom_llm_provider: elevenlabs",
    reply("200 OK", &[("content-type", "audio/mpeg")], "abc"),
    "/v1/text-to-speech/Joanna",
    "xi-api-key: replacement"
)]
#[tokio::test]
async fn router_speech_provider_keys(
    #[case] model: &str,
    #[case] provider: &str,
    #[case] success: Vec<u8>,
    #[case] path: &str,
    #[case] expected: &str,
) {
    let upstream = serve_each(vec![unavailable(), success]).unwrap();
    let base = upstream.address;
    let source = format!(
        "model_list:
  - model_name: tts
    model_info: {{id: primary}}
    litellm_params: {{model: {model}, api_key: deployed, api_base: 'http://{base}/v1'}}
  - model_name: backup
    model_info: {{id: secondary}}
    litellm_params: {{model: {model}, api_key: spare, api_base: 'http://{base}'}}
router_settings: {{num_retries: 0, fallbacks: [{{tts: [{{model: backup, api_key: replacement, voice: Joanna{provider}}}]}}]}}"
    );
    let routes = audio_router(routed_state(config_with(&source, &[]), None));
    let mut request = authenticated_request(SPEECH, None);
    *request.body_mut() =
        Body::from(r#"{"model":"tts","input":"hello","voice":"alloy","api_key":"caller"}"#);
    let response = routes.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-litellm-model-id"], "secondary");
    assert_eq!(body_bytes(response).await, b"abc");
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.len(), 2);
    assert!(
        sent[0]
            .head
            .to_ascii_lowercase()
            .contains("authorization: bearer caller")
    );
    assert!(sent[1].line.starts_with(&format!("POST {path}")));
    if provider == ", custom_llm_provider: openai" {
        let request_body: SpeechRequest = serde_json::from_str(&sent[1].body).unwrap();
        assert_eq!(request_body.model, model);
    }
    let headers = sent[1].head.to_ascii_lowercase();
    assert!(headers.contains(expected));
    assert!(!headers.contains("bearer caller"));
    assert!(!headers.contains("bearer spare"));
}
