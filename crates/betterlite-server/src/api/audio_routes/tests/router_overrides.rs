use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::StatusCode;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve_each;
use betterlite_openai::chat::deployment::vertex::{
    VertexChatAnswer, VertexChatCall, VertexChatDispatch, VertexChatFuture, VertexEntry,
};
use rstest::rstest;
use rust_decimal::Decimal;
use serde::Deserialize;
use tower::ServiceExt as _;

use super::router_calls::{app, price};
use super::support::{authenticated_request, body_bytes, config_with};
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_completion::tests::install_router;
use crate::routes::tests::{executor_and_shared, router};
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
    let config = config_with(&source, &[]);
    let (mut executor, shared) = executor_and_shared(&config, BTreeMap::new(), None);
    if deployment.contains("gemini") {
        executor.vertex_chat = Some(Arc::new(Gemini));
    }
    let state = Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(shared),
    ));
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
pub(super) struct SpeechRequest {
    pub(super) model: String,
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

const LIMITED: [(&str, &str); 2] = [
    ("x-request-id", "last"),
    ("x-ratelimit-remaining-requests", "0"),
];

#[tokio::test]
async fn router_vertex_beta_headers() {
    let upstream = serve_each(vec![reply(
        "429 Too Many Requests",
        &LIMITED,
        r#"{"error":{"code":429,"message":"slow down"}}"#,
    )])
    .unwrap();
    let state = fallback(
        &format!("http://{}", upstream.address),
        "lyria-002, custom_llm_provider: openai, vertex_project: audio-project, vertex_location: us-east1, vertex_credentials: audio-account",
        "openai",
    );
    router_calls(&state).unwrap().audio.seed_vertex();
    let mut request = authenticated_request(PATH, AUTH);
    *request.body_mut() = Body::from(
        r#"{"model":"backup","input":"hello","voice":"alloy","custom_llm_provider":"vertex_ai_beta"}"#,
    );
    let response = router(state, Router::new(), Router::new())
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers()["llm_provider-x-request-id"], "last");
    assert_eq!(response.headers()["x-ratelimit-remaining-requests"], "0");
    assert!(
        upstream.finish().unwrap()[0]
            .line
            .contains("lyria-002:predict")
    );
}

#[rstest]
#[case::minimax("minimax", vec![reply("200 OK", &LIMITED, r#"{"status":0,"data":{}}"#)], "POST /v1/t2a_v2")]
#[case::runway("runwayml", vec![
    reply("200 OK", &[("x-request-id", "submission")], r#"{"id":"job"}"#),
    reply("200 OK", &LIMITED, r#"{"status":"FAILED","failure":"refused"}"#),
], "GET /v1/tasks/job")]
#[tokio::test]
async fn router_decoding_headers(
    #[case] provider: &str,
    #[case] replies: Vec<Vec<u8>>,
    #[case] path: &str,
) {
    let upstream = serve_each(replies).unwrap();
    let state = fallback(&format!("http://{}", upstream.address), "tts-1", "openai");
    let mut request = authenticated_request(PATH, AUTH);
    *request.body_mut() = Body::from(format!(
        r#"{{"model":"backup","input":"hello","custom_llm_provider":"{provider}"}}"#
    ));
    let response = router(state, Router::new(), Router::new())
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(response.headers()["llm_provider-x-request-id"], "last");
    assert_eq!(response.headers()["x-ratelimit-remaining-requests"], "0");
    assert!(
        upstream
            .finish()
            .unwrap()
            .last()
            .unwrap()
            .line
            .starts_with(path)
    );
}

struct Gemini;

impl VertexChatDispatch for Gemini {
    fn dispatch<'call>(&'call self, call: VertexChatCall<'call>) -> VertexChatFuture<'call> {
        Box::pin(async move {
            let target = call.request;
            assert_eq!(target.entry, VertexEntry::Beta);
            assert_eq!(target.model, "gemini-2.5-flash-preview-tts");
            assert_eq!(target.project.as_deref(), Some("audio-project"));
            let chat = &target.request;
            assert_eq!(chat.passthrough["modalities"], serde_json::json!(["audio"]));
            assert_eq!(chat.passthrough["audio"]["voice"], "alloy");
            assert_eq!(chat.passthrough["audio"]["format"], "pcm16");
            let messages = serde_json::to_value(&chat.messages).unwrap();
            assert_eq!(messages[0]["role"], "user");
            assert_eq!(messages[0]["content"], "hello");
            Ok(VertexChatAnswer::Complete {
                body: br#"{"id":"chat","object":"chat.completion","created":1,"model":"gemini-2.5-flash-preview-tts","choices":[{"index":0,"message":{"role":"assistant","audio":{"data":"AAEC"}}}],"usage":{"prompt_tokens":4,"completion_tokens":3,"total_tokens":7}}"#.to_vec(),
                headers: http::HeaderMap::new(),
            })
        })
    }
}

#[tokio::test]
async fn router_vertex_gemini_bridge() {
    let upstream = serve_each(vec![fail_primary()]).unwrap();
    let state = fallback(
        &format!("http://{}", upstream.address),
        "gemini-2.5-flash-preview-tts, custom_llm_provider: openai",
        "vertex_ai_beta, vertex_project: audio-project, vertex_location: us-east1",
    );
    let response = router(state, Router::new(), Router::new())
        .oneshot(authenticated_request(PATH, AUTH))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-litellm-model-id"], "secondary");
    assert_eq!(response.headers()["content-type"], "audio/wav");
    // 4 prompt tokens at 5e-07 and 3 completion tokens at 1e-05
    assert_eq!(price(&response), Decimal::new(32, 6));
    let wav = body_bytes(response).await;
    assert!(wav.starts_with(b"RIFF"));
    assert_eq!(&wav[44..], &[0_u8, 1, 2]);
    assert_eq!(upstream.finish().unwrap().len(), 1);
}

#[tokio::test]
async fn router_ignores_false_specific_deployment() {
    let served = reply("200 OK", &[("content-type", "audio/mpeg")], "ID3");
    let upstream = serve_each(vec![served]).unwrap();
    let (_state, routes) = app(&format!("http://{}/v1", upstream.address), "num_retries: 0");
    let mut request = authenticated_request(PATH, AUTH);
    *request.body_mut() = Body::from(
        r#"{"model":"tts","input":"hello","voice":"alloy","specific_deployment":false}"#,
    );
    let response = routes.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-litellm-model-id"], "spoken");
    assert_eq!(upstream.finish().unwrap().len(), 1);
}
