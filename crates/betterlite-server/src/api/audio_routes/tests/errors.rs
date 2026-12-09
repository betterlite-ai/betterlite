use std::collections::BTreeMap;

use axum::body::Body;
use axum::http::StatusCode;
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};

use crate::api::audio_routes::calls::AudioFailure;
use crate::api::audio_routes::{render, transcription};

use super::support::{
    FakeCalls, FakeHooks, Part, SPEECH_BODY, SPEECH_CONFIG, WHISPER_CONFIG, audio_state, body_json,
    config_with, generic_failure, header_text, http_failure, multipart, post, post_json,
    proxy_failure, transcription_form,
};

pub(super) async fn run() {
    missing_speech_argument().await;
    unreadable_form().await;
    speech_http_exception().await;
    speech_proxy_exception().await;
    speech_generic().await;
    transcription_http_exception().await;
    transcription_proxy_exception().await;
    transcription_generic().await;
    filename_none().await;
    empty_filename().await;
}

// a speech body without its model fails like LiteLLM's missing-argument path: no provider call, 500
async fn missing_speech_argument() {
    let calls = FakeCalls::new();
    let config = config_with(SPEECH_CONFIG, &[]);
    let response = post_json(
        audio_state(&config, None, &calls, None),
        "/v1/audio/speech",
        r#"{"input":"hello","voice":"alloy"}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(calls.speech_count(), 0);
    let body = body_json(response).await;
    assert_eq!(
        body.pointer("/error/type").and_then(JsonValue::as_str),
        Some("None")
    );
    assert_eq!(
        body.pointer("/error/code").and_then(JsonValue::as_str),
        Some("500")
    );
}

// a multipart form too broken to parse is a 400 from the form decoder, never a provider call
async fn unreadable_form() {
    let calls = FakeCalls::new();
    let config = config_with(WHISPER_CONFIG, &[]);
    let response = post(
        audio_state(&config, None, &calls, None),
        "/v1/audio/transcriptions",
        &[("content-type", "multipart/form-data; boundary=b083")],
        None,
        Body::from("not a multipart body"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(calls.transcription_count(), 0);
    let body = body_json(response).await;
    assert_eq!(
        body.pointer("/error/code").and_then(JsonValue::as_str),
        Some("400")
    );
}

async fn speech_failure_response(failure: AudioFailure) -> Response {
    let calls = FakeCalls::new();
    let hooks = FakeHooks::new();
    hooks.fail_pre_call(failure);
    let config = config_with(SPEECH_CONFIG, &[]);
    post(
        audio_state(&config, None, &calls, Some(&hooks)),
        "/v1/audio/speech",
        &[
            ("content-type", "application/json"),
            ("x-litellm-call-id", "call-audio"),
        ],
        None,
        Body::from(SPEECH_BODY),
    )
    .await
}

async fn transcription_failure_response(failure: AudioFailure) -> Response {
    let calls = FakeCalls::new();
    let hooks = FakeHooks::new();
    hooks.fail_pre_call(failure);
    let config = config_with(WHISPER_CONFIG, &[]);
    let form = transcription_form("whisper");
    post(
        audio_state(&config, None, &calls, Some(&hooks)),
        "/v1/audio/transcriptions",
        &[
            ("content-type", form.0.as_str()),
            ("x-litellm-call-id", "call-audio"),
        ],
        None,
        Body::from(form.1),
    )
    .await
}

async fn speech_http_exception() {
    let response =
        speech_failure_response(http_failure(418, "blocked", &[("x-kept", "kept")])).await;
    assert_eq!(response.status(), StatusCode::from_u16(418).expect("418"));
    assert_eq!(header_text(&response, "x-kept"), Some(String::from("kept")));
    assert_eq!(
        header_text(&response, "x-litellm-call-id"),
        Some(String::from("call-audio"))
    );
    let body = body_json(response).await;
    let expected: JsonValue = serde_json::from_str(r#"{"detail":"blocked"}"#).expect("the detail");
    assert_eq!(body, expected);
}

fn permission_exception() -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: String::from("blocked"),
        error_type: String::from("permission_error"),
        param: None,
        code: ExceptionCode::Status(403),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

async fn speech_proxy_exception() {
    let response = speech_failure_response(proxy_failure(permission_exception())).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = body_json(response).await;
    assert_eq!(
        body.pointer("/error/message").and_then(JsonValue::as_str),
        Some("blocked")
    );
    assert_eq!(
        body.pointer("/error/type").and_then(JsonValue::as_str),
        Some("permission_error")
    );
    assert_eq!(
        body.pointer("/error/code").and_then(JsonValue::as_str),
        Some("403")
    );
    assert_eq!(body.pointer("/error/param"), Some(&JsonValue::Null));
}

async fn speech_generic() {
    let response = speech_failure_response(generic_failure("boom")).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = body_json(response).await;
    assert_eq!(
        body.pointer("/error/type").and_then(JsonValue::as_str),
        Some("None")
    );
    assert_eq!(
        body.pointer("/error/param").and_then(JsonValue::as_str),
        Some("None")
    );
    assert_eq!(
        body.pointer("/error/code").and_then(JsonValue::as_str),
        Some("500")
    );
}

async fn transcription_http_exception() {
    let response =
        transcription_failure_response(http_failure(418, "blocked", &[("x-kept", "kept")])).await;
    assert_eq!(response.status(), StatusCode::from_u16(418).expect("418"));
    assert_eq!(header_text(&response, "x-kept"), None);
    assert_eq!(
        header_text(&response, "x-litellm-call-id"),
        Some(String::from("call-audio"))
    );
    let body = body_json(response).await;
    assert_eq!(
        body.pointer("/error/message").and_then(JsonValue::as_str),
        Some("blocked")
    );
    assert_eq!(
        body.pointer("/error/type").and_then(JsonValue::as_str),
        Some("None")
    );
    assert_eq!(
        body.pointer("/error/param").and_then(JsonValue::as_str),
        Some("None")
    );
    assert_eq!(
        body.pointer("/error/code").and_then(JsonValue::as_str),
        Some("418")
    );
}

async fn transcription_proxy_exception() {
    let response = transcription_failure_response(proxy_failure(permission_exception())).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = body_json(response).await;
    assert_eq!(
        body.pointer("/error/type").and_then(JsonValue::as_str),
        Some("permission_error")
    );
    assert_eq!(body.pointer("/error/param"), Some(&JsonValue::Null));
    assert_eq!(
        body.pointer("/error/code").and_then(JsonValue::as_str),
        Some("500")
    );
}

async fn transcription_generic() {
    let response = transcription_failure_response(generic_failure("boom")).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = body_json(response).await;
    assert_eq!(
        body.pointer("/error/type").and_then(JsonValue::as_str),
        Some("None")
    );
    assert_eq!(
        body.pointer("/error/param").and_then(JsonValue::as_str),
        Some("None")
    );
    assert_eq!(
        body.pointer("/error/code").and_then(JsonValue::as_str),
        Some("500")
    );
}

async fn filename_none() {
    let failure = transcription::filename_check(None).expect_err("a missing filename is refused");
    let response = render::transcription_failure(failure, "call-none", false);
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = body_json(response).await;
    assert_eq!(
        body.pointer("/error/message").and_then(JsonValue::as_str),
        Some("File name is None. Please check your file name")
    );
    assert_eq!(
        body.pointer("/error/type").and_then(JsonValue::as_str),
        Some("bad_request")
    );
    assert_eq!(
        body.pointer("/error/param").and_then(JsonValue::as_str),
        Some("file")
    );
    assert_eq!(
        body.pointer("/error/code").and_then(JsonValue::as_str),
        Some("500")
    );
    transcription::filename_check(Some("")).expect("an empty filename is not None");
}

async fn empty_filename() {
    let calls = FakeCalls::new();
    let config = config_with(WHISPER_CONFIG, &[]);
    let form = multipart(&[
        Part {
            name: "file",
            filename: Some(""),
            content_type: Some("audio/wav"),
            value: b"RIFF-wav",
        },
        Part {
            name: "model",
            filename: None,
            content_type: None,
            value: b"whisper",
        },
    ]);
    let response = post(
        audio_state(&config, None, &calls, None),
        "/v1/audio/transcriptions",
        &[("content-type", form.0.as_str())],
        None,
        Body::from(form.1),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(calls.last_transcription().filename, "");
}
