use std::collections::BTreeMap;

use axum::body::Body;
use axum::http::StatusCode;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;

use super::support::{
    FakeCalls, LIMITED_CONFIG, Part, SPEECH_CONFIG, WHISPER_CONFIG, audio_state, body_json,
    config_with, multipart, post,
};

pub(super) async fn run() {
    configured_limit().await;
    unlimited_at_cap().await;
    unlimited_over_cap().await;
    speech_body_over_cap().await;
    nonpositive_chunk().await;
}

async fn upload(config: &Config, model: &str, bytes: &[u8]) -> (StatusCode, JsonValue, usize) {
    let calls = FakeCalls::new();
    let form = multipart(&[
        Part {
            name: "file",
            filename: Some("a.wav"),
            content_type: Some("audio/wav"),
            value: bytes,
        },
        Part {
            name: "model",
            filename: None,
            content_type: None,
            value: model.as_bytes(),
        },
    ]);
    let response = post(
        audio_state(config, None, &calls, None),
        "/v1/audio/transcriptions",
        &[("content-type", form.0.as_str())],
        None,
        Body::from(form.1),
    )
    .await;
    let status = response.status();
    let count = calls.transcription_count();
    (status, body_json(response).await, count)
}

async fn configured_limit() {
    let config = config_with(LIMITED_CONFIG, &[]);
    let at_limit = vec![0_u8; 0x0010_0000];
    let (status, _body, calls) = upload(&config, "whisper", &at_limit).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(calls, 1);

    let over_limit = vec![0_u8; 0x0010_0001];
    let (over_status, over_body, over_calls) = upload(&config, "whisper", &over_limit).await;
    assert_eq!(over_status, StatusCode::BAD_REQUEST);
    assert_eq!(over_calls, 0);
    assert_eq!(
        over_body.pointer("/error/type").and_then(JsonValue::as_str),
        Some("bad_request")
    );
    assert_eq!(
        over_body
            .pointer("/error/param")
            .and_then(JsonValue::as_str),
        Some("file")
    );
    assert_eq!(
        over_body.pointer("/error/code").and_then(JsonValue::as_str),
        Some("400")
    );
}

async fn unlimited_at_cap() {
    let config = config_with(LIMITED_CONFIG, &[]);
    let at_cap = vec![0_u8; 0x0100_0000];
    let (status, _body, calls) = upload(&config, "unlimited", &at_cap).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(calls, 1);
}

async fn unlimited_over_cap() {
    let config = config_with(LIMITED_CONFIG, &[]);
    let over_cap = vec![0_u8; 0x0100_0001];
    let (status, body, calls) = upload(&config, "unlimited", &over_cap).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(calls, 0);
    assert_eq!(
        body.pointer("/error/type").and_then(JsonValue::as_str),
        Some("invalid_request_error")
    );
    assert_eq!(
        body.pointer("/error/param").and_then(JsonValue::as_str),
        Some("file")
    );
    assert_eq!(
        body.pointer("/error/code").and_then(JsonValue::as_str),
        Some("request_too_large")
    );
}

async fn speech_body_over_cap() {
    let calls = FakeCalls::new();
    let config = config_with(SPEECH_CONFIG, &[]);
    let over_cap = vec![b' '; 0x0100_0001];
    let response = post(
        audio_state(&config, None, &calls, None),
        "/v1/audio/speech",
        &[("content-type", "application/json")],
        None,
        Body::from(over_cap),
    )
    .await;
    let status = response.status();
    let body = body_json(response).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(calls.speech_count(), 0);
    assert_eq!(
        body.pointer("/error/type").and_then(JsonValue::as_str),
        Some("invalid_request_error")
    );
    assert_eq!(
        body.pointer("/error/param").and_then(JsonValue::as_str),
        Some("body")
    );
    assert_eq!(
        body.pointer("/error/code").and_then(JsonValue::as_str),
        Some("request_too_large")
    );
}

async fn nonpositive_chunk() {
    for value in ["0", "-1"] {
        let lookup =
            BTreeMap::from([(String::from("AUDIO_SPEECH_CHUNK_SIZE"), String::from(value))]);
        let error = ConfigLoader { lookup }
            .load(WHISPER_CONFIG)
            .expect_err("the chunk size is refused");
        assert!(
            error.to_string().contains("AUDIO_SPEECH_CHUNK_SIZE"),
            "the error names the setting: {error}"
        );
    }
    let configured = config_with(WHISPER_CONFIG, &[("AUDIO_SPEECH_CHUNK_SIZE", "3")]);
    assert_eq!(configured.sections.audio_routes.audio_speech_chunk_size, 3);
}
