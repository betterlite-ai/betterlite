#![cfg(test)]

use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::Helper as _;
use serde_json::{Value, json};

use super::Op;

// Every expected answer below is LiteLLM's own, captured from the pinned commit's config classes.
fn answer(call: &Value) -> Value {
    Op::decode_and_run(call).unwrap()
}

fn failure(call: &Value) -> HelperError {
    *Op::decode_and_run(call).unwrap_err()
}

#[test]
fn an_image_generation_answers_litellms_predict_request() {
    let call = json!({
        "op": "image_generation",
        "environment": {"gemini_api_key": "studio-key"},
        "model": "imagen-4.0-generate-001",
        "prompt": "a lighthouse",
        "options": {"n": 2_i32, "size": "1024x1024"},
    });
    assert_eq!(
        answer(&call),
        json!({
            "url": "https://generativelanguage.googleapis.com/v1beta/models/imagen-4.0-generate-001:predict",
            "headers": {"x-goog-api-key": "studio-key", "Content-Type": "application/json"},
            "body": {
                "instances": [{"prompt": "a lighthouse"}],
                "parameters": {"sampleCount": 2_i32, "aspectRatio": "1:1", "imageSize": "1K"},
            },
        })
    );
}

#[test]
fn an_image_generation_takes_the_call_key_before_the_environment_key() {
    let call = json!({
        "op": "image_generation",
        "environment": {"google_api_key": "google-key", "gemini_api_key": "environment-key"},
        "api_key": "call-key",
        "model": "imagen-4.0-generate-001",
        "prompt": "a lighthouse",
    });
    let answered = answer(&call);
    assert_eq!(
        answered
            .pointer("/headers/x-goog-api-key")
            .and_then(Value::as_str),
        Some("call-key")
    );
}

#[test]
fn an_image_generation_without_a_gemini_key_answers_litellms_value_error() {
    let call = json!({
        "op": "image_generation",
        "environment": {"google_api_key": "google-key"},
        "model": "imagen-4.0-generate-001",
        "prompt": "a lighthouse",
    });
    let error = failure(&call);
    assert_eq!(error.class, "ValueError");
    assert_eq!(error.message, "GEMINI_API_KEY is not set");
}

#[test]
fn an_image_edit_posts_litellms_inline_data_parts() {
    let call = json!({
        "op": "image_edit",
        "environment": {"gemini_api_key": "studio-key"},
        "model": "gemini-2.5-flash-image",
        "prompt": "add a hat",
        "image": "89504e470d0a1a0a",
    });
    assert_eq!(
        answer(&call),
        json!({
            "url": "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash-image:generateContent",
            "headers": {"x-goog-api-key": "studio-key", "Content-Type": "application/json"},
            "body": {
                "contents": [{"parts": [
                    {"inlineData": {"mimeType": "image/png", "data": "iVBORw0KGgo="}},
                    {"text": "add a hat"},
                ]}],
                "generationConfig": {"response_modalities": ["IMAGE", "TEXT"]},
            },
        })
    );
}

#[test]
fn a_transcription_posts_litellms_interaction_request() {
    let call = json!({
        "op": "transcription",
        "environment": {"google_api_key": "studio-key", "gemini_api_base": "https://studio.example"},
        "model": "gemini-2.5-flash",
        "filename": "clip.wav",
        "content_type": "audio/wav",
        "audio": "617564696f",
        "options": {"language": "en", "response_format": "json"},
    });
    assert_eq!(
        answer(&call),
        json!({
            "url": "https://studio.example/v1beta/interactions",
            "headers": {
                "Content-Type": "application/json",
                "x-goog-api-key": "studio-key",
                "Api-Revision": "2026-05-20",
            },
            "body": {
                "model": "gemini-2.5-flash",
                "input": [{"type": "audio", "data": "YXVkaW8=", "mime_type": "audio/wav"}],
                "generation_config": {"transcription_config": {"language_codes": ["en-US"]}},
            },
        })
    );
}

#[test]
fn a_transcription_prefers_the_gemini_environment_key_without_a_google_key() {
    let call = json!({
        "op": "transcription",
        "environment": {"gemini_api_key": "gemini-key"},
        "model": "gemini-2.5-flash",
        "filename": "clip.wav",
        "content_type": "audio/wav",
        "audio": "617564696f",
    });
    let answered = answer(&call);
    assert_eq!(
        answered
            .pointer("/headers/x-goog-api-key")
            .and_then(Value::as_str),
        Some("gemini-key")
    );
}
