#![cfg(test)]

mod aliases;
mod deviations;
mod errors;
mod formats;
mod handler_hooks;
mod media;
mod models;
mod provider_reads;
pub(crate) mod support;
mod watsonx_reads;

use std::fs;
use std::path::PathBuf;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::audio_routes::decode_speech_request;
use tower::ServiceExt as _;

use super::production;
use super::transcription_form::UPLOAD_SAFETY_LIMITS;
use support::{
    AUTH_CONFIG, FakeCalls, SPEECH_BODY, SPEECH_CONFIG, audio_state, body_json, config_with,
    full_router, header_text, key_caller, post, speech_deployment,
};

#[tokio::test]
async fn audio_route_aliases() {
    aliases::run().await;
}

#[tokio::test]
async fn audio_user_model_and_form() {
    Box::pin(models::run()).await;
}

#[tokio::test]
async fn speech_media_and_chunks() {
    media::run().await;
}

#[tokio::test]
async fn transcription_response_formats() {
    formats::run().await;
}

#[tokio::test]
async fn audio_error_shapes() {
    errors::run().await;
}

#[tokio::test]
async fn compatibility_deviations() {
    deviations::run().await;
}

// an authenticated speech body with no input reaches the audio handler through the server router: its own 500, never a 404
#[tokio::test]
async fn server_audio_route_table() {
    let application = full_router(&config_with(AUTH_CONFIG, &[]));
    let request = Request::post("/v1/audio/speech")
        .header("content-type", "application/json")
        .header("authorization", "Bearer sk-test")
        .body(Body::from(r#"{"model":"tts"}"#))
        .expect("the request builds");
    let response = application
        .oneshot(request)
        .await
        .expect("the router answers");
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = body_json(response).await;
    assert_eq!(
        body.pointer("/error/message").and_then(JsonValue::as_str),
        Some("the speech request has no input")
    );
}

// the source key's limits answer on the response, read through the caller the auth middleware installs
#[tokio::test]
async fn key_limit_headers() {
    let calls = FakeCalls::new();
    let config = config_with(SPEECH_CONFIG, &[]);
    let response = post(
        audio_state(&config, None, &calls, None),
        "/v1/audio/speech",
        &[("content-type", "application/json")],
        Some(key_caller(r#"{"rpm_limit": 5}"#)),
        Body::from(SPEECH_BODY),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        header_text(&response, "x-litellm-key-rpm-limit"),
        Some(String::from("5"))
    );
}

// a written api base reaches the provider connection, and an empty one is dropped instead of sent
#[test]
fn connection_base_keeps_written_base() {
    let written = speech_deployment(Some("http://tts.mock/v1"));
    assert_eq!(
        production::connection_base(&written).api_base,
        Some(String::from("http://tts.mock/v1"))
    );
    let mut emptied = speech_deployment(Some("http://tts.mock/v1"));
    emptied.api_base.clear();
    assert_eq!(production::connection_base(&emptied).api_base, None);
}

// the upload safety limits keep the decoder's per-event and item caps; the file size check reads only max_json_bytes
#[test]
fn upload_safety_limits() {
    assert_eq!(UPLOAD_SAFETY_LIMITS.max_event_bytes, 1024 * 1024);
    assert_eq!(UPLOAD_SAFETY_LIMITS.max_items, 64 * 1024);
}

// this corpus replay runs under the gate's replays_corpus filter, as the sibling modules' replays do
#[test]
fn replays_corpus() {
    let seeds = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/audio_routes");
    let replayed = fs::read_dir(seeds)
        .expect("the corpus directory exists")
        .map(|entry| {
            let seed = fs::read(entry.expect("an entry is readable").path()).expect("a seed reads");
            let _outcome = decode_speech_request(&seed, &ApiLimits::default());
        })
        .count();
    assert!(replayed >= 6);
}
