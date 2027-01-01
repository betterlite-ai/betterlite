#![cfg(test)]

mod aliases;
mod deviations;
mod errors;
mod formats;
mod handler_hooks;
mod live_attempts;
mod live_secrets;
mod media;
mod models;
mod own_log;
mod provider_fixture;
mod provider_reads;
pub(crate) mod support;
mod watsonx_reads;

use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use axum::Router;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::audio_routes::decode_speech_request;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as Captured;
use betterlite_http_fixture::server::{Serving, serve};
use rstest::rstest;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use super::production;
use super::transcription_form::UPLOAD_SAFETY_LIMITS;
use support::{
    AUTH_CONFIG, FakeCalls, Part, SPEECH_BODY, SPEECH_CONFIG, audio_state, body_json, config_with,
    full_router, header_text, key_caller, multipart, post, speech_deployment,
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

fn groq_upload(format: &str, extra: Option<(&str, &str)>) -> Request<Body> {
    let fields = [
        ("model", "voice"),
        ("language", "en"),
        ("temperature", "0"),
        ("keywords[]", "betterlite"),
        ("response_format", format),
    ];
    let mut parts: Vec<Part<'_>> = fields
        .into_iter()
        .chain(extra)
        .map(|(name, value)| Part {
            name,
            filename: None,
            content_type: None,
            value: value.as_bytes(),
        })
        .collect();
    parts.push(Part {
        name: "file",
        filename: Some("voice.wav"),
        content_type: Some("audio/wav"),
        value: b"recording",
    });
    let (content_type, body) = multipart(&parts);
    Request::post("/v1/audio/transcriptions")
        .header("content-type", content_type)
        .header("authorization", "Bearer sk-test")
        .body(Body::from(body))
        .unwrap()
}

const GROQ_REPLY: &str = r#"{"text":"Hello"}"#;

fn groq_app(deployment: &str, settings: &str, provider: &str) -> (Router, Serving) {
    let answer = reply("200 OK", &[("content-type", "application/json")], provider);
    let server = serve(answer, Duration::ZERO).unwrap();
    let source = format!(
        "general_settings: {{master_key: sk-test}}\nmodel_list:\n  - model_name: voice\n    litellm_params: {{model: groq/whisper-large-v3, api_base: 'http://{}/v1', {deployment}}}\nlitellm_settings: {{{settings}}}\n",
        server.address
    );
    let loaded = config_with(
        &source,
        &[
            ("OPENAI_API_KEY", "openai-only"),
            ("OPENAI_ORGANIZATION", "private-org"),
        ],
    );
    (full_router(&loaded), server)
}

async fn captured_upload(server: Serving) -> Result<Captured, FixtureError> {
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || server.finish());
    tasks.join_next().await.unwrap().unwrap()
}

#[rstest]
#[case::verbose_json(
    "api_key: deployment-key",
    false,
    "verbose_json",
    None,
    "deployment-key"
)]
#[case::global_drop("drop_params: false", true, "srt", None, "global-key")]
#[case::deployment_drop("drop_params: true", false, "srt", None, "global-key")]
#[case::form_drop("drop_params: false", false, "srt", Some(("drop_params", "true")), "global-key")]
#[tokio::test]
async fn groq_gateway_upload(
    #[case] options: &str,
    #[case] global_drop: bool,
    #[case] format: &str,
    #[case] extra: Option<(&str, &str)>,
    #[case] key: &str,
) {
    let settings = format!("api_key: global-key, drop_params: {global_drop}");
    let (app, server) = groq_app(options, &settings, GROQ_REPLY);
    let response = app.oneshot(groq_upload(format, extra)).await.unwrap();
    let status = response.status();
    let body = body_json(response).await;
    let captured = captured_upload(server).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body.get("text").and_then(JsonValue::as_str), Some("Hello"));
    assert_eq!(body.get("usage"), Some(&JsonValue::Null));
    let sent = captured.unwrap();
    assert!(sent.line.starts_with("POST /v1/audio/transcriptions "));
    let head = sent.head.to_ascii_lowercase();
    assert!(head.contains(&format!("authorization: bearer {key}\r\n")));
    assert!(!head.contains("openai-organization"));
    assert!(!head.contains("openai-only"));
    assert!(sent.body.contains("\r\n\r\nwhisper-large-v3\r\n"));
    assert!(sent.body.contains("\r\n\r\nen\r\n"));
    assert!(sent.body.contains("name=\"temperature\"\r\n\r\n0\r\n"));
    assert!(
        sent.body
            .contains("name=\"keywords[]\"\r\n\r\nbetterlite\r\n")
    );
    assert!(sent.body.contains("\r\n\r\nrecording\r\n"));
    assert!(!sent.body.contains("drop_params"));
    if format == "srt" {
        assert!(!sent.body.contains("response_format"));
        assert!(body.get("words").is_none());
    } else {
        assert!(sent.body.contains("\r\n\r\nverbose_json\r\n"));
        assert_eq!(body.get("words"), Some(&JsonValue::Null));
        assert_eq!(body.get("segments"), Some(&JsonValue::Null));
    }
}

#[tokio::test]
async fn groq_gateway_preserves_supplied_usage_and_words() {
    let provider = concat!(
        r#"{"text":"Hello","language":"en","duration":1.5,"segments":[],"#,
        r#""words":[{"word":"Hello","start":0.0,"end":1.0}],"#,
        r#""usage":{"type":"duration","seconds":1.5},"x_groq":{"id":"internal"}}"#,
    );
    let (app, server) = groq_app("api_key: groq-key", "drop_params: false", provider);
    let response = app
        .oneshot(groq_upload("verbose_json", None))
        .await
        .unwrap();
    captured_upload(server).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    let expected: JsonValue = serde_json::from_str(provider).unwrap();
    assert_eq!(body.get("usage"), expected.get("usage"));
    assert_eq!(body.get("words"), expected.get("words"));
    assert_eq!(body.get("segments"), expected.get("segments"));
    assert!(body.get("x_groq").is_none());
}

#[tokio::test]
async fn groq_gateway_refuses_srt_before_transport() {
    let (app, server) = groq_app("api_key: groq-key", "drop_params: false", GROQ_REPLY);
    let response = app.oneshot(groq_upload("srt", None)).await.unwrap();
    assert!(matches!(
        captured_upload(server).await,
        Err(FixtureError::NoRequest)
    ));
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = body_json(response).await;
    let message = body
        .pointer("/error/message")
        .and_then(JsonValue::as_str)
        .unwrap();
    assert!(
        message.contains("Groq doesn't support response_format=srt"),
        "{message}"
    );
    assert_eq!(body.pointer("/error/param"), Some(&JsonValue::Null));
    assert_eq!(
        body.pointer("/error/type").and_then(JsonValue::as_str),
        Some("None")
    );
    assert_eq!(
        body.pointer("/error/code").and_then(JsonValue::as_str),
        Some("400")
    );
}

#[tokio::test]
async fn groq_gateway_cannot_use_an_openai_key() {
    let (app, server) = groq_app(
        "drop_params: false",
        "openai_key: openai-global",
        GROQ_REPLY,
    );
    let response = app.oneshot(groq_upload("json", None)).await.unwrap();
    assert!(matches!(
        captured_upload(server).await,
        Err(FixtureError::NoRequest)
    ));
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = body_json(response).await;
    let message = body
        .pointer("/error/message")
        .and_then(JsonValue::as_str)
        .unwrap();
    assert!(
        message.contains("the transcription API key is not set"),
        "{message}"
    );
}

#[tokio::test]
async fn groq_gateway_names_unknown_multipart_fields() {
    let (app, server) = groq_app("api_key: groq-key", "drop_params: false", GROQ_REPLY);
    let request = groq_upload("json", Some(("unrecognized_option", "abc")));
    let response = app.oneshot(request).await.unwrap();
    assert!(matches!(
        captured_upload(server).await,
        Err(FixtureError::NoRequest)
    ));
    let body = body_json(response).await;
    let message = body
        .pointer("/error/message")
        .and_then(JsonValue::as_str)
        .unwrap();
    assert!(message.contains("unrecognized_option"), "{message}");
}

#[tokio::test]
async fn groq_gateway_rejects_an_invalid_temperature() {
    let (app, server) = groq_app("api_key: groq-key", "drop_params: false", GROQ_REPLY);
    let request = groq_upload("json", Some(("temperature", "invalid")));
    let response = app.oneshot(request).await.unwrap();
    assert!(matches!(
        captured_upload(server).await,
        Err(FixtureError::NoRequest)
    ));
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = body_json(response).await;
    assert_eq!(
        body.pointer("/error/param").and_then(JsonValue::as_str),
        Some("temperature")
    );
}

mod router_calls;
mod router_overrides;
