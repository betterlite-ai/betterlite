use axum::body::Body;
use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;

use super::support::{
    FakeCalls, FakeHooks, WHISPER_CONFIG, audio_state, body_json, config_with, header_map,
    header_text, post, transcription_form,
};

pub(super) async fn run() {
    json_format().await;
    verbose_format().await;
    text_formats().await;
    provider_headers().await;
    callback_over_provider().await;
}

async fn transcription_reply(provider: &str) -> (StatusCode, Option<String>, JsonValue) {
    let calls = FakeCalls::new();
    calls.transcription_body(provider);
    let config = config_with(WHISPER_CONFIG, &[]);
    let form = transcription_form("whisper");
    let response = post(
        audio_state(&config, None, &calls, None),
        "/v1/audio/transcriptions",
        &[("content-type", form.0.as_str())],
        None,
        Body::from(form.1),
    )
    .await;
    let status = response.status();
    let content_type = header_text(&response, "content-type");
    (status, content_type, body_json(response).await)
}

async fn json_format() {
    let (status, content_type, body) = transcription_reply(r#"{"text":"Hello"}"#).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type, Some(String::from("application/json")));
    let expected: JsonValue = serde_json::from_str(r#"{"text":"Hello"}"#).expect("the reply");
    assert_eq!(body, expected);
    assert!(body.get("duration").is_none());
}

async fn verbose_format() {
    let provider = concat!(
        r#"{"text":"Hello","language":"en","duration":2.5,"#,
        r#""words":[{"word":"Hello","start":0.0,"end":1.0}],"#,
        r#""segments":[{"id":0,"text":"Hello","start":0.0,"end":1.0}]}"#
    );
    let (status, _content_type, body) = transcription_reply(provider).await;
    assert_eq!(status, StatusCode::OK);
    let expected: JsonValue = serde_json::from_str(provider).expect("the provider shape");
    assert_eq!(body, expected);
}

async fn text_formats() {
    let srt = "1\n00:00:00,000 --> 00:00:01,000\nHello\n";
    let vtt = "WEBVTT\n\n00:00.000 --> 00:01.000\nHello\n";
    for document in [srt, vtt] {
        let encoded = serde_json::to_string(&JsonValue::from(document)).expect("the reply");
        let provider = format!("{{\"text\":{encoded}}}");
        let (status, content_type, body) = transcription_reply(&provider).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(content_type, Some(String::from("application/json")));
        assert_ne!(content_type.as_deref(), Some("text/event-stream"));
        assert_eq!(body.get("text").and_then(JsonValue::as_str), Some(document));
    }
}

async fn provider_headers() {
    let calls = FakeCalls::new();
    calls.transcription_headers(AdditionalHeaders::from([(
        String::from("x-test"),
        Json::Text(String::from("provider")),
    )]));
    let config = config_with(WHISPER_CONFIG, &[]);
    let form = transcription_form("whisper");
    let response = post(
        audio_state(&config, None, &calls, None),
        "/v1/audio/transcriptions",
        &[("content-type", form.0.as_str())],
        None,
        Body::from(form.1),
    )
    .await;
    assert_eq!(
        header_text(&response, "x-test"),
        Some(String::from("provider"))
    );
    assert!(header_text(&response, "x-litellm-call-id").is_some());
}

async fn callback_over_provider() {
    let calls = FakeCalls::new();
    calls.transcription_headers(AdditionalHeaders::from([
        (String::from("x-test"), Json::Text(String::from("provider"))),
        (String::from("x-keep"), Json::Text(String::from("provider"))),
    ]));
    let hooks = FakeHooks::new();
    hooks.answer_headers(header_map(&[
        ("x-test", "callback"),
        ("x-keep", "callback"),
    ]));
    let config = config_with(WHISPER_CONFIG, &[]);
    let form = transcription_form("whisper");
    let response = post(
        audio_state(&config, None, &calls, Some(&hooks)),
        "/v1/audio/transcriptions",
        &[("content-type", form.0.as_str())],
        None,
        Body::from(form.1),
    )
    .await;
    assert_eq!(
        header_text(&response, "x-test"),
        Some(String::from("callback"))
    );
    assert_eq!(
        header_text(&response, "x-keep"),
        Some(String::from("callback"))
    );
}
