use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::StatusCode;
use axum::response::Response;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve_each;
use rust_decimal::Decimal;
use tower::ServiceExt as _;

use super::support::{authenticated_request, body_bytes, body_json, config_with};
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

fn app(base: &str, settings: &str) -> (Arc<ServerState>, Router) {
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

fn price(response: &Response) -> Decimal {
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
    assert!(calls.audio.handoff.get(id).is_none());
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
    let transcript = r#"{"text":"hello","usage":{"type":"duration","seconds":10}}"#;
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
    assert_eq!(body["error"]["param"], JsonValue::Null);
}

#[tokio::test]
async fn router_speech_fallback() {
    let upstream = serve_each(vec![
        unavailable(),
        reply("200 OK", &[("content-type", "audio/mpeg")], "backup"),
    ])
    .unwrap();
    let (_state, routes) = app(
        &format!("http://{}/v1", upstream.address),
        "num_retries: 0, fallbacks: [{tts: [backup]}]",
    );
    let response = routes
        .oneshot(authenticated_request(SPEECH, AUTH))
        .await
        .unwrap();
    let requests = upstream.finish().unwrap();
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
    let response = routes
        .oneshot(authenticated_request(TRANSCRIPT, AUTH))
        .await
        .unwrap();
    let requests = upstream.finish().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].body.contains("whisper-1"));
    assert!(requests[1].body.contains("gpt-4o-transcribe"));
    assert!(requests.iter().all(|sent| sent.body.contains("RIFF-wav")));
    assert_eq!(response.headers()["x-litellm-attempted-fallbacks"], "1");
    assert_eq!(response.headers()["x-litellm-model-id"], "alternate");
    assert_eq!(price(&response), Decimal::new(4, 4));
    assert_eq!(body_json(response).await["text"], "answer");
}

#[tokio::test]
async fn router_unknown_speech_model() {
    let (state, routes) = app("http://127.0.0.1:1/v1", "num_retries: 0");
    let mut request = authenticated_request(SPEECH, AUTH);
    *request.body_mut() = Body::from(r#"{"model":"unlisted","input":"hello","voice":"alloy"}"#);
    let response = routes.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_released(&state, &response);
    let body = body_json(response).await;
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("unlisted")
    );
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
    let state = state_for(&config_with("general_settings: {master_key: sk-test}", &[]));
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
