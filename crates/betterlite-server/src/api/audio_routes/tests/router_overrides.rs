use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::StatusCode;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve_each;
use rstest::rstest;
use serde::Deserialize;
use tower::ServiceExt as _;

use super::support::{authenticated_request, body_bytes, config_with};
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_completion::tests::install_router;
use crate::routes::tests::{router, state_for};
use crate::state::ServerState;

const PATH: &str = "/v1/audio/speech";
const AUTH: Option<&str> = Some("Bearer sk-test");
const JSON: [(&str, &str); 1] = [("content-type", "application/json")];

fn fallback(base: &str, deployment: &str, params: &str) -> Arc<ServerState> {
    let source = format!(
        "general_settings: {{master_key: sk-test}}
litellm_settings: {{vertex_project: default-project, vertex_location: europe-west4}}
model_list:
  - model_name: tts
    model_info: {{id: primary}}
    litellm_params: {{model: openai/tts-1, api_key: deployed, api_base: '{base}/v1'}}
  - model_name: backup
    model_info: {{id: secondary}}
    litellm_params: {{model: {deployment}, api_key: spare, api_base: '{base}'}}
router_settings: {{num_retries: 0, fallbacks: [{{tts: [{{model: backup, custom_llm_provider: {params}}}]}}]}}"
    );
    let state = state_for(&config_with(&source, &[]));
    assert!(install_router(&state, false));
    state
}

fn fail_primary() -> Vec<u8> {
    reply(
        "500 Internal Server Error",
        &JSON,
        r#"{"error":{"message":"try the backup","type":"server_error"}}"#,
    )
}

#[derive(Deserialize)]
struct SpeechRequest {
    model: String,
}

#[tokio::test]
async fn router_existing_prefix() {
    let upstream = serve_each(vec![
        fail_primary(),
        reply("200 OK", &[("content-type", "audio/mpeg")], "ID3"),
    ])
    .unwrap();
    let state = fallback(
        &format!("http://{}", upstream.address),
        "openai/tts-1, custom_llm_provider: minimax",
        "openai",
    );
    let response = router(state, Router::new(), Router::new())
        .oneshot(authenticated_request(PATH, AUTH))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let sent = upstream.finish().unwrap();
    assert_eq!(sent[1].line, "POST /audio/speech HTTP/1.1");
    let request: SpeechRequest = serde_json::from_str(&sent[1].body).unwrap();
    assert_eq!(request.model, "tts-1");
}

#[rstest]
#[case::vertex("vertex_ai")]
#[case::beta("vertex_ai_beta")]
#[tokio::test]
async fn router_vertex_settings(#[case] provider: &str) {
    let upstream = serve_each(vec![
        fail_primary(),
        reply(
            "200 OK",
            &JSON,
            r#"{"predictions":[{"audioContent":"SUQz"}]}"#,
        ),
    ])
    .unwrap();
    let state = fallback(
        &format!("http://{}", upstream.address),
        "lyria-002, custom_llm_provider: openai",
        &format!(
            "{provider}, vertex_project: audio-project, vertex_location: us-east1, vertex_credentials: audio-account"
        ),
    );
    router_calls(&state).unwrap().audio.seed_vertex();
    let response = router(state, Router::new(), Router::new())
        .oneshot(authenticated_request(PATH, AUTH))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-litellm-model-id"], "secondary");
    assert_eq!(body_bytes(response).await, b"ID3");
    let sent = upstream.finish().unwrap();
    assert_eq!(
        sent[1].line,
        "POST /v1/projects/audio-project/locations/us-east1/publishers/google/models/lyria-002:predict HTTP/1.1"
    );
    assert!(
        sent[1]
            .head
            .to_ascii_lowercase()
            .contains("authorization: bearer audio-token")
    );
}

#[tokio::test]
async fn router_elevenlabs_headers() {
    let upstream = serve_each(vec![reply(
        "429 Too Many Requests",
        &[
            ("x-request-id", "limited"),
            ("x-ratelimit-remaining-requests", "0"),
        ],
        r#"{"detail":"slow down"}"#,
    )])
    .unwrap();
    let state = fallback(&format!("http://{}", upstream.address), "tts-1", "openai");
    let mut request = authenticated_request(PATH, AUTH);
    *request.body_mut() = Body::from(
        r#"{"model":"backup","input":"hello","voice":"Joanna","custom_llm_provider":"elevenlabs"}"#,
    );
    let response = router(state, Router::new(), Router::new())
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers()["llm_provider-x-request-id"], "limited");
    assert_eq!(response.headers()["x-ratelimit-remaining-requests"], "0");
    let sent = upstream.finish().unwrap();
    assert!(sent[0].line.starts_with("POST /v1/text-to-speech/Joanna"));
}
