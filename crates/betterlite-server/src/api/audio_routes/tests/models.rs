use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use axum::body::Body;
use axum::http::StatusCode;
use betterlite_models::decisions::Json;
use betterlite_openai::api::audio_file_input::{AudioStream, AuthorizedAudioFiles};
use tower::ServiceExt as _;

use crate::api::audio_routes::upload::{NamedUpload, NoFiles};

use super::support::{
    FakeCalls, FakeHooks, MODERATION_CONFIG, Part, SPEECH_BODY, SPEECH_CONFIG, WHISPER_CONFIG,
    audio_state, config_with, generic_failure, http_failure, json_list, multipart, post, post_json,
    transcription_form, user_caller,
};

pub(super) async fn run() {
    speech_user_fill().await;
    transcription_user_fill().await;
    speech_user_model().await;
    transcription_models().await;
    repeated_model().await;
    granularities().await;
    call_id_wins().await;
    upload_closed_on_hook_failure().await;
    upload_closed_on_provider_failure().await;
    upload_closed_on_success().await;
    named_upload_stream();
    no_file_reads_fail();
}

async fn speech_user_fill() {
    let bodies = [
        (SPEECH_BODY, Json::Text(String::from("u"))),
        (
            r#"{"model":"tts","input":"hello","voice":"alloy","user":null}"#,
            Json::Text(String::from("u")),
        ),
        (
            r#"{"model":"tts","input":"hello","voice":"alloy","user":""}"#,
            Json::Text(String::new()),
        ),
    ];
    for (body, expected) in bodies {
        let calls = FakeCalls::new();
        let hooks = FakeHooks::new();
        let config = config_with(SPEECH_CONFIG, &[]);
        let response = post(
            audio_state(&config, None, &calls, Some(&hooks)),
            "/v1/audio/speech",
            &[("content-type", "application/json")],
            Some(user_caller("u")),
            Body::from(body),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(hooks.seen()[0].data.get("user"), Some(&expected));
    }
}

async fn transcription_user_fill() {
    for (user, expected) in [(None, "u"), (Some(""), "")] {
        let calls = FakeCalls::new();
        let hooks = FakeHooks::new();
        let config = config_with(WHISPER_CONFIG, &[]);
        let form = transcription_form_user(user);
        let response = post(
            audio_state(&config, None, &calls, Some(&hooks)),
            "/v1/audio/transcriptions",
            &[("content-type", form.0.as_str())],
            Some(user_caller("u")),
            Body::from(form.1),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            hooks.seen()[0].data.get("user"),
            Some(&Json::Text(String::from(expected)))
        );
    }
}

fn transcription_form_user(user: Option<&str>) -> (String, Vec<u8>) {
    let mut parts = vec![
        Part {
            name: "file",
            filename: Some("a.wav"),
            content_type: Some("audio/wav"),
            value: b"RIFF-wav",
        },
        Part {
            name: "model",
            filename: None,
            content_type: None,
            value: b"whisper",
        },
    ];
    if let Some(user) = user {
        parts.push(Part {
            name: "user",
            filename: None,
            content_type: None,
            value: user.as_bytes(),
        });
    }
    multipart(&parts)
}

async fn speech_user_model() {
    let cli_calls = FakeCalls::new();
    let cli_config = config_with(SPEECH_CONFIG, &[]);
    let response = post_json(
        audio_state(&cli_config, Some("cli"), &cli_calls, None),
        "/v1/audio/speech",
        SPEECH_BODY,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(cli_calls.last_speech().model, "cli");

    let body_calls = FakeCalls::new();
    let body_config = config_with(SPEECH_CONFIG, &[]);
    let body_response = post_json(
        audio_state(&body_config, None, &body_calls, None),
        "/v1/audio/speech",
        SPEECH_BODY,
    )
    .await;
    assert_eq!(body_response.status(), StatusCode::OK);
    assert_eq!(body_calls.last_speech().model, "tts");
}

async fn transcription_models() {
    assert_eq!(
        transcription_model(MODERATION_CONFIG, Some("cli")).await,
        "cli"
    );
    assert_eq!(
        transcription_model(MODERATION_CONFIG, None).await,
        "moderator"
    );
    assert_eq!(transcription_model(WHISPER_CONFIG, None).await, "whisper");
}

async fn transcription_model(source: &str, user_model: Option<&str>) -> String {
    let calls = FakeCalls::new();
    let config = config_with(source, &[]);
    let form = transcription_form("whisper");
    let response = post(
        audio_state(&config, user_model, &calls, None),
        "/v1/audio/transcriptions",
        &[("content-type", form.0.as_str())],
        None,
        Body::from(form.1),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        calls.last_transcription().data.get("file").is_none(),
        "the file field belongs to the upload, not the request data"
    );
    calls.last_transcription().model
}

async fn repeated_model() {
    let calls = FakeCalls::new();
    let config = config_with(SPEECH_CONFIG, &[]);
    let body = r#"{"model":"first","input":"hello","voice":"alloy","model":"last"}"#;
    let response = post_json(
        audio_state(&config, None, &calls, None),
        "/v1/audio/speech",
        body,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(calls.last_speech().model, "last");

    let form_calls = FakeCalls::new();
    let form_config = config_with(WHISPER_CONFIG, &[]);
    let form = repeated_model_form();
    let form_response = post(
        audio_state(&form_config, None, &form_calls, None),
        "/v1/audio/transcriptions",
        &[("content-type", form.0.as_str())],
        None,
        Body::from(form.1),
    )
    .await;
    assert_eq!(form_response.status(), StatusCode::OK);
    assert_eq!(form_calls.last_transcription().model, "last");
}

fn repeated_model_form() -> (String, Vec<u8>) {
    multipart(&[
        Part {
            name: "file",
            filename: Some("a.wav"),
            content_type: Some("audio/wav"),
            value: b"RIFF-wav",
        },
        Part {
            name: "model",
            filename: None,
            content_type: None,
            value: b"first",
        },
        Part {
            name: "model",
            filename: None,
            content_type: None,
            value: b"last",
        },
    ])
}

async fn granularities() {
    let calls = FakeCalls::new();
    let config = config_with(WHISPER_CONFIG, &[]);
    let form = multipart(&[
        Part {
            name: "file",
            filename: Some("a.wav"),
            content_type: Some("audio/wav"),
            value: b"RIFF-wav",
        },
        Part {
            name: "model",
            filename: None,
            content_type: None,
            value: b"whisper",
        },
        Part {
            name: "timestamp_granularities[]",
            filename: None,
            content_type: None,
            value: b"word",
        },
        Part {
            name: "timestamp_granularities[]",
            filename: None,
            content_type: None,
            value: b"segment",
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
    let data = calls.last_transcription().data;
    assert_eq!(
        data.get("timestamp_granularities"),
        Some(&json_list(&["word", "segment"]))
    );
}

async fn call_id_wins() {
    let calls = FakeCalls::new();
    let hooks = FakeHooks::new();
    let config = config_with(SPEECH_CONFIG, &[]);
    let body = r#"{"model":"tts","input":"hello","voice":"alloy","litellm_call_id":"forged"}"#;
    let response = post(
        audio_state(&config, None, &calls, Some(&hooks)),
        "/v1/audio/speech",
        &[
            ("content-type", "application/json"),
            ("x-litellm-call-id", "call-audio"),
        ],
        None,
        Body::from(body),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        super::support::header_text(&response, "x-litellm-call-id"),
        Some(String::from("call-audio"))
    );
    let seen = hooks.seen();
    assert_eq!(seen[0].call_id, "call-audio");
    assert_eq!(
        seen[0].data.get("litellm_call_id"),
        Some(&Json::Text(String::from("call-audio")))
    );

    let form_calls = FakeCalls::new();
    let form_hooks = FakeHooks::new();
    let form_config = config_with(WHISPER_CONFIG, &[]);
    let form = call_id_form();
    let form_response = post(
        audio_state(&form_config, None, &form_calls, Some(&form_hooks)),
        "/v1/audio/transcriptions",
        &[
            ("content-type", form.0.as_str()),
            ("x-litellm-call-id", "call-audio"),
        ],
        None,
        Body::from(form.1),
    )
    .await;
    assert_eq!(form_response.status(), StatusCode::OK);
    assert_eq!(
        form_hooks.seen()[0].data.get("litellm_call_id"),
        Some(&Json::Text(String::from("call-audio")))
    );
}

fn call_id_form() -> (String, Vec<u8>) {
    multipart(&[
        Part {
            name: "file",
            filename: Some("a.wav"),
            content_type: Some("audio/wav"),
            value: b"RIFF-wav",
        },
        Part {
            name: "model",
            filename: None,
            content_type: None,
            value: b"whisper",
        },
        Part {
            name: "litellm_call_id",
            filename: None,
            content_type: None,
            value: b"forged",
        },
    ])
}

async fn upload_closed_on_hook_failure() {
    let calls = FakeCalls::new();
    let hooks = FakeHooks::new();
    hooks.fail_pre_call(http_failure(418, "blocked", &[("x-kept", "kept")]));
    let config = config_with(WHISPER_CONFIG, &[]);
    let state = audio_state(&config, None, &calls, Some(&hooks));
    let closes = Arc::clone(&state.upload_closes);
    let form = transcription_form("whisper");
    let response = post(
        state,
        "/v1/audio/transcriptions",
        &[("content-type", form.0.as_str())],
        None,
        Body::from(form.1),
    )
    .await;
    assert_eq!(response.status(), StatusCode::from_u16(418).expect("418"));
    assert_eq!(closes.load(Ordering::SeqCst), 1);
    assert_eq!(calls.transcription_count(), 0);
}

async fn upload_closed_on_provider_failure() {
    let calls = FakeCalls::new();
    calls.transcription_failure(generic_failure("boom"));
    let hooks = FakeHooks::new();
    let config = config_with(WHISPER_CONFIG, &[]);
    let state = audio_state(&config, None, &calls, Some(&hooks));
    let closes = Arc::clone(&state.upload_closes);
    let form = transcription_form("whisper");
    let response = post(
        state,
        "/v1/audio/transcriptions",
        &[("content-type", form.0.as_str())],
        None,
        Body::from(form.1),
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(closes.load(Ordering::SeqCst), 1);
}

async fn upload_closed_on_success() {
    let calls = FakeCalls::new();
    let hooks = FakeHooks::new();
    let config = config_with(WHISPER_CONFIG, &[]);
    let state = audio_state(&config, None, &calls, Some(&hooks));
    let closes = Arc::clone(&state.upload_closes);
    let form = transcription_form("whisper");
    let response = post(
        state,
        "/v1/audio/transcriptions",
        &[("content-type", form.0.as_str())],
        None,
        Body::from(form.1),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(closes.load(Ordering::SeqCst), 1);
}

// the named stream hands process_audio_file its filename and bytes once, and close counts once
fn named_upload_stream() {
    let closes = Arc::new(AtomicUsize::new(0));
    let mut upload = NamedUpload::new(String::from("a.wav"), vec![1_u8, 2, 3], Arc::clone(&closes));
    assert_eq!(upload.name(), Some("a.wav"));
    assert_eq!(
        upload.read().expect("the upload reads"),
        Some(vec![1_u8, 2, 3])
    );
    assert!(upload.tell().is_none());
    assert!(upload.seek(0).is_none());
    upload.close();
    upload.close();
    assert_eq!(closes.load(Ordering::SeqCst), 1);
}

// the in-memory upload has no path handle to offer the health check file opener
fn no_file_reads_fail() {
    let files = NoFiles;
    let read_error = files
        .read(Path::new("/audio"))
        .expect_err("the memory upload refuses a path read");
    assert!(read_error.to_string().contains("in memory"));
    assert!(files.open(Path::new("/audio")).is_err());
}
