#![cfg(test)]

use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::Request;
use axum::routing::post;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::health_cycle::ports::{ProbeRequest, ProviderHealth as _};
use rstest::rstest;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_tungstenite::accept_hdr_async;
use tokio_tungstenite::tungstenite::handshake::server;

use super::probes;
use crate::routes::tests::{empty_config, state_for};

const TEST_KEY: &str = "sk-health-provider";
const PROMPT: &str = "health check prompt";
const CONTENT: &str = "application/json";

fn probe_request(mode: &str, model: &str, base_url: String) -> ProbeRequest {
    let parameters = JsonObject::from([
        (String::from("model"), Json::Text(model.to_owned())),
        (String::from("api_base"), Json::Text(base_url)),
        (String::from("api_key"), Json::Text(TEST_KEY.to_owned())),
    ]);
    ProbeRequest {
        params: parameters,
        mode: Some(mode.to_owned()),
        prompt: PROMPT.to_owned(),
        input: vec![PROMPT.to_owned()],
    }
}

#[rstest]
#[case::speech(
    "audio_speech",
    "openai/tts-1",
    "/v1/audio/speech",
    ("audio/mpeg", "audio bytes"),
    PROMPT
)]
#[case::transcription(
    "audio_transcription",
    "openai/whisper-1",
    "/v1/audio/transcriptions",
    (CONTENT, r#"{"text":"transcribed"}"#),
    "audio.wav"
)]
#[case::rerank(
    "rerank", "cohere/rerank-english-v3.0", "/v2/rerank", (CONTENT, r#"{"id":"rank-test","results":[{"index":0,"relevance_score":0.9}],"usage":{"total_tokens":5}}"#), PROMPT,
)]
#[case::responses(
    "responses", "openai/gpt-4o", "/v1/responses", (CONTENT, r#"{"id":"resp_health","object":"response","model":"gpt-4o","created_at":1,"output":[],"status":"completed","parallel_tool_calls":true,"tools":[],"tool_choice":"auto"}"#), PROMPT,
)]
#[case::evaluation(
    "evaluation", "openai/jev-oracle", "/v1/decisions", (CONTENT, r#"{"model":"jev-oracle","answers":[{"type":"predicate","name":"reachable","probability":0.9}],"usage":{"input_tokens":3,"output_tokens":5,"total_tokens":8}}"#), "Is the service reachable?",
)]
#[case::video(
    "video_generation",
    "openai/sora-2",
    "/v1/videos",
    (CONTENT, r#"{"object":"video","id":"video_health","status":"queued","created_at":1,"model":"sora-2"}"#),
    PROMPT
)]
#[case::image_edit(
    "image_edit",
    "openai/gpt-image-1",
    "/v1/images/edits",
    (CONTENT, r#"{"created":1,"data":[{"b64_json":"aW1hZ2U="}]}"#),
    "small yellow star"
)]
#[tokio::test]
async fn native_health_probes_send_the_mode_specific_request(
    #[case] mode: &str,
    #[case] model: &str,
    #[case] path: &str,
    #[case] response: (&'static str, &'static str),
    #[case] expected_body: &str,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = format!("http://{}", listener.local_addr().unwrap());
    let (content_type, body) = response;
    let (observed, mut requests) = mpsc::channel(1);
    let vendor = Router::new().route(
        path,
        post(move |request: Request<Body>| {
            let captured = observed.clone();
            async move {
                let (parts, wire) = request.into_parts();
                let uploaded = to_bytes(wire, 0x0010_0000_usize).await.unwrap();
                captured.try_send((parts.headers, uploaded)).unwrap();
                ([("content-type", content_type)], body)
            }
        }),
    );
    let mut tasks = JoinSet::new();
    tasks.spawn(async move { axum::serve(listener, vendor).await.unwrap() });
    let base = if matches!(mode, "rerank" | "evaluation") {
        root
    } else {
        format!("{root}/v1")
    };
    let state = state_for(&empty_config());
    let (probe, _live) = probes(&state);
    let result = probe.check(probe_request(mode, model, base)).await;
    result.unwrap();
    let (headers, uploaded) = requests.try_recv().unwrap();
    assert_eq!(headers["authorization"], "Bearer sk-health-provider");
    if mode == "image_edit" {
        let png = b"\x89PNG\r\n\x1a\n";
        assert!(uploaded.windows(png.len()).any(|bytes| bytes == png));
    }
    assert!(
        uploaded
            .windows(expected_body.len())
            .any(|part| part == expected_body.as_bytes())
    );
}

#[tokio::test]
async fn live_chat_probe_preserves_provider_failure_status_and_raw_request() {
    let upstream = serve(
        reply(
            "401 Unauthorized",
            &[("content-type", CONTENT)],
            r#"{"error":{"message":"provider refused this health key","type":"invalid_request_error","code":"invalid_api_key"}}"#,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let base = format!("http://{}/v1", upstream.address);
    let state = state_for(&empty_config());
    let (probe, _live) = probes(&state);
    let error = probe
        .check(probe_request("chat", "openai/gpt-4o-mini", base))
        .await
        .unwrap_err();
    assert_eq!(error.status_code, 401);
    assert!(error.message.contains("provider refused this health key"));
    let raw = serde_json::to_string(&error.raw_request_typed_dict.unwrap()).unwrap();
    assert!(raw.contains("chat/completions"));
    assert!(raw.contains(PROMPT));
    assert!(!raw.contains(TEST_KEY));
    assert_eq!(
        upstream.finish().unwrap().line,
        "POST /v1/chat/completions HTTP/1.1"
    );
}

#[tokio::test]
async fn realtime_probe_upgrades_the_configured_endpoint_with_the_provider_key() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("ws://{}/v1/realtime", listener.local_addr().unwrap());
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        let (socket, _peer) = listener.accept().await.unwrap();
        let mut captured = None;
        accept_hdr_async(socket, |request: &server::Request, response| {
            captured = Some(request.clone());
            Ok(response)
        })
        .await
        .unwrap();
        captured.unwrap()
    });
    let state = state_for(&empty_config());
    let (probe, _live) = probes(&state);
    timeout(
        Duration::from_secs(5),
        probe.check(probe_request("realtime", "openai/gpt-realtime", base)),
    )
    .await
    .unwrap()
    .unwrap();
    let request = tasks.join_next().await.unwrap().unwrap();
    assert_eq!(request.uri().path(), "/v1/realtime");
    assert_eq!(request.uri().query(), Some("model=gpt-realtime"));
    assert_eq!(
        request.headers()["authorization"],
        "Bearer sk-health-provider"
    );
}
