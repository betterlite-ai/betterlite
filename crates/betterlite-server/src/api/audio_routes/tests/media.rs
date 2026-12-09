use std::sync::atomic::Ordering;

use axum::body::Body;
use axum::http::StatusCode;
use betterlite_config::types::Config;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_openai::speech::request::SpeechFormat;
use futures_util::StreamExt as _;
use tower::ServiceExt as _;

use crate::api::audio_routes::calls::AudioCallType;

use super::support::{
    FakeCalls, FakeHooks, SPEECH_BODY, SPEECH_CONFIG, WHISPER_CONFIG, audio_state, body_bytes,
    config_with, header_map, header_text, post, post_json, releasing_source, transcription_form,
};

pub(super) async fn run() {
    media_types().await;
    format_forwarding().await;
    option_fields().await;
    three_byte_chunks().await;
    default_chunk_size().await;
    disconnect_releases_source().await;
    callback_headers().await;
    hooks_seen_are_pre_call_and_response_headers().await;
}

async fn media_types() {
    let (status, content_type, bytes) =
        speech_answer(Some("audio/wav; charset=x"), Some("mp3")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type, Some(String::from("audio/wav")));
    assert_eq!(bytes.as_slice(), b"abc".as_slice());

    let (_status, pcm_type, _pcm) =
        speech_answer(Some("application/octet-stream"), Some("pcm")).await;
    assert_eq!(pcm_type, Some(String::from("audio/pcm")));

    let (_status, unknown_type, _unknown) = speech_answer(None, Some("xyz")).await;
    assert_eq!(unknown_type, Some(String::from("audio/mpeg")));

    let (_status, absent_type, _absent) =
        speech_answer(Some("application/octet-stream"), None).await;
    assert_eq!(absent_type, Some(String::from("audio/mpeg")));
}

// every requested format the route knows: its client media type and the wire format it forwards
async fn format_forwarding() {
    let cases: [(&str, &str, Option<SpeechFormat>); 8] = [
        ("mp3", "audio/mpeg", Some(SpeechFormat::Mp3)),
        ("aac", "audio/aac", Some(SpeechFormat::Aac)),
        ("flac", "audio/flac", Some(SpeechFormat::Flac)),
        ("opus", "audio/opus", Some(SpeechFormat::Opus)),
        ("pcm", "audio/pcm", Some(SpeechFormat::Pcm)),
        ("wav", "audio/wav", Some(SpeechFormat::Wav)),
        ("mpa", "audio/m4a", None),
        ("mpga", "audio/mpga", None),
    ];
    for (requested, mime, format) in cases {
        let calls = FakeCalls::new();
        calls.speech_bytes(&[b"abc"], None);
        let config = config_with(SPEECH_CONFIG, &[]);
        let response = post_json(
            audio_state(&config, None, &calls, None),
            "/v1/audio/speech",
            &speech_format_body(Some(requested)),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            header_text(&response, "content-type"),
            Some(String::from(mime))
        );
        assert_eq!(calls.last_speech().options.response_format, format);
    }
}

async fn option_fields() {
    let calls = FakeCalls::new();
    calls.speech_bytes(&[b"abc"], None);
    let config = config_with(SPEECH_CONFIG, &[]);
    let body = concat!(
        r#"{"model":"tts","input":"hello","voice":"alloy","#,
        r#""speed":1.5,"instructions":"calm"}"#
    );
    let response = post_json(
        audio_state(&config, None, &calls, None),
        "/v1/audio/speech",
        body,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let options = calls.last_speech().options;
    assert_eq!(
        options.speed.map(|value| value.to_string()),
        Some(String::from("1.5"))
    );
    assert_eq!(options.instructions, Some(String::from("calm")));
}

async fn speech_answer(
    upstream: Option<&str>,
    requested: Option<&str>,
) -> (StatusCode, Option<String>, Vec<u8>) {
    let calls = FakeCalls::new();
    calls.speech_bytes(&[b"abc"], upstream);
    let config = config_with(SPEECH_CONFIG, &[]);
    let response = post_json(
        audio_state(&config, None, &calls, None),
        "/v1/audio/speech",
        &speech_format_body(requested),
    )
    .await;
    let status = response.status();
    let content_type = header_text(&response, "content-type");
    (status, content_type, body_bytes(response).await)
}

fn speech_format_body(requested: Option<&str>) -> String {
    match requested {
        Some(format) => format!(
            r#"{{"model":"tts","input":"hello","voice":"alloy","response_format":"{format}"}}"#
        ),
        None => String::from(SPEECH_BODY),
    }
}

async fn three_byte_chunks() {
    let expected = vec![b"abc".to_vec(), b"def".to_vec(), b"g".to_vec()];
    let config = config_with(SPEECH_CONFIG, &[("AUDIO_SPEECH_CHUNK_SIZE", "3")]);
    assert_eq!(chunk_frames(&config, &[b"abcdefg"]).await, expected);
    assert_eq!(chunk_frames(&config, &[b"ab", b"cdefg"]).await, expected);
}

async fn default_chunk_size() {
    let config = config_with(SPEECH_CONFIG, &[]);
    assert_eq!(config.sections.audio_routes.audio_speech_chunk_size, 8192);
    let long = vec![7_u8; 9000];
    let frames = chunk_frames(&config, &[long.as_slice()]).await;
    assert_eq!(frames, vec![vec![7_u8; 8192], vec![7_u8; 808]]);
}

async fn chunk_frames(config: &Config, source: &[&[u8]]) -> Vec<Vec<u8>> {
    let calls = FakeCalls::new();
    calls.speech_bytes(source, Some("audio/wav"));
    let response = post_json(
        audio_state(config, None, &calls, None),
        "/v1/audio/speech",
        SPEECH_BODY,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut frames = response.into_body().into_data_stream();
    let mut chunks = Vec::new();
    while let Some(frame) = frames.next().await {
        chunks.push(frame.expect("the frame reads").to_vec());
    }
    chunks
}

async fn disconnect_releases_source() {
    let calls = FakeCalls::new();
    let (source, released, second_seen) =
        releasing_source(vec![b"first".to_vec(), b"second".to_vec()]);
    calls.speech_stream(source);
    let config = config_with(SPEECH_CONFIG, &[("AUDIO_SPEECH_CHUNK_SIZE", "3")]);
    let response = post_json(
        audio_state(&config, None, &calls, None),
        "/v1/audio/speech",
        SPEECH_BODY,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut frames = response.into_body().into_data_stream();
    let first = frames
        .next()
        .await
        .expect("the first frame")
        .expect("the first frame reads");
    assert_eq!(first.as_ref(), b"fir");
    assert!(!released.load(Ordering::SeqCst));
    drop(frames);
    assert!(released.load(Ordering::SeqCst));
    assert!(!second_seen.load(Ordering::SeqCst));
}

async fn callback_headers() {
    let calls = FakeCalls::new();
    calls.speech_bytes(&[b"abc"], Some("audio/wav"));
    let hooks = FakeHooks::new();
    hooks.answer_headers(header_map(&[
        ("x-test", "callback"),
        ("content-type", "audio/custom"),
    ]));
    let config = config_with(SPEECH_CONFIG, &[]);
    let speech_response = post_json(
        audio_state(&config, None, &calls, Some(&hooks)),
        "/v1/audio/speech",
        SPEECH_BODY,
    )
    .await;
    assert_eq!(
        header_text(&speech_response, "x-test"),
        Some(String::from("callback"))
    );
    assert_eq!(
        header_text(&speech_response, "content-type"),
        Some(String::from("audio/custom"))
    );
    assert_eq!(
        body_bytes(speech_response).await.as_slice(),
        b"abc".as_slice()
    );

    let form_calls = FakeCalls::new();
    form_calls.transcription_headers(AdditionalHeaders::from([(
        String::from("x-test"),
        Json::Text(String::from("provider")),
    )]));
    let form_hooks = FakeHooks::new();
    form_hooks.answer_headers(header_map(&[("x-test", "callback")]));
    let form_config = config_with(WHISPER_CONFIG, &[]);
    let form = transcription_form("whisper");
    let form_response = post(
        audio_state(&form_config, None, &form_calls, Some(&form_hooks)),
        "/v1/audio/transcriptions",
        &[("content-type", form.0.as_str())],
        None,
        Body::from(form.1),
    )
    .await;
    assert_eq!(
        header_text(&form_response, "x-test"),
        Some(String::from("callback"))
    );
}

async fn hooks_seen_are_pre_call_and_response_headers() {
    let calls = FakeCalls::new();
    let hooks = FakeHooks::new();
    let config = config_with(SPEECH_CONFIG, &[]);
    let response = post_json(
        audio_state(&config, None, &calls, Some(&hooks)),
        "/v1/audio/speech",
        SPEECH_BODY,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let seen = hooks.seen();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].call_type, AudioCallType::Speech);
    assert_eq!(seen[1].call_type, AudioCallType::Speech);
}
