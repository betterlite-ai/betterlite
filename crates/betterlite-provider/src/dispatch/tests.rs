#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_core::api::deepgram::transcription::request::DeepgramTranscriptionConfig;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object;
use http::header::CONTENT_TYPE;
use rstest::rstest;
use secrecy::SecretString;

use super::deepgram::DeepgramTranscription;
use super::elevenlabs::ElevenLabsTranscription;
use super::hosted_vllm::HostedVllmTranscription;
use crate::api::transcription_contract::AudioTranscriptionConfig as _;
use crate::api::transcription_http::config::{
    Headers, TranscriptionHttpConfig, UrlInput, Validation,
};

#[rstest]
#[case::elevenlabs(
    &ElevenLabsTranscription { api_key: Some(SecretString::from("fallback")), api_base: String::from("http://eleven") },
    &["language", "temperature"], "xi-api-key", "explicit", "https://upstream/v1/speech-to-text"
)]
#[case::deepgram(
    &DeepgramTranscription { settings: DeepgramTranscriptionConfig::from_environment(&BTreeMap::new()) },
    &["language"], "Authorization", "Token explicit", "https://upstream/listen?model=m&diarize=true"
)]
#[case::hosted_vllm(
    &HostedVllmTranscription { api_key: String::from("fallback") },
    &["language", "prompt", "response_format", "temperature", "timestamp_granularities"],
    "Authorization", "Bearer explicit", "https://upstream/v1/audio/transcriptions"
)]
fn transcription_http_contract(
    #[case] config: &dyn TranscriptionHttpConfig,
    #[case] supported: &[&str],
    #[case] header: &str,
    #[case] expected: &str,
    #[case] endpoint: &str,
) {
    assert_eq!(config.supported_openai_params("m"), supported);
    let headers = Headers::new();
    let optional: Object = serde_json::from_str(r#"{"diarize":true}"#).unwrap();
    let litellm_params = Object::new();
    let validation = Validation {
        api_key: Some("explicit"),
        headers: &headers,
        model: "m",
        messages: &[],
        optional_params: &optional,
        litellm_params: &litellm_params,
    };
    assert_eq!(
        config
            .validate_environment(&validation)
            .unwrap()
            .get(header)
            .map(String::as_str),
        Some(expected),
    );
    let input = UrlInput {
        api_base: Some("https://upstream/"),
        api_key: validation.api_key,
        model: validation.model,
        optional_params: &optional,
        litellm_params: &litellm_params,
    };
    assert_eq!(config.complete_transcription_url(&input).unwrap(), endpoint);
}

#[rstest]
#[case::elevenlabs(
    &ElevenLabsTranscription { api_key: None, api_base: String::new() },
    br#"{"text":"hello","language_code":"en"}"#
)]
#[case::deepgram(
    &DeepgramTranscription { settings: DeepgramTranscriptionConfig::from_environment(&BTreeMap::new()) },
    br#"{"metadata":{"duration":1},"results":{"channels":[{"alternatives":[{"transcript":"hello"}]}]}}"#
)]
fn speech_providers_transcription_serializes_null_usage(
    #[case] config: &dyn TranscriptionHttpConfig,
    #[case] body: &[u8],
) {
    let response = config
        .transform_audio_response(&UpstreamResponse {
            status: 200,
            headers: http::HeaderMap::new(),
            body: body.to_vec(),
        })
        .unwrap();
    let encoded = serde_json::to_string(&response).unwrap();
    let fields: JsonObject = serde_json::from_str(&encoded).unwrap();
    assert_eq!(fields.get("text"), Some(&Json::Text(String::from("hello"))));
    assert_eq!(fields.get("usage"), Some(&Json::Null));
}

#[test]
fn speech_providers_hosted_json_rejects_malformed_and_empty_replies() {
    let config = HostedVllmTranscription {
        api_key: String::from("key"),
    };
    let malformed = UpstreamResponse {
        status: 200,
        headers: http::HeaderMap::from_iter([(
            CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        )]),
        body: b"invalid json".to_vec(),
    };
    config.transform_audio_response(&malformed).unwrap_err();
    let empty = UpstreamResponse {
        status: 200,
        headers: http::HeaderMap::new(),
        body: b"{}".to_vec(),
    };
    config.transform_audio_response(&empty).unwrap_err();
    let invalid_utf8 = UpstreamResponse {
        status: 200,
        headers: http::HeaderMap::new(),
        body: vec![0xff_u8],
    };
    config.transform_audio_response(&invalid_utf8).unwrap_err();
}

#[rstest]
#[case::text("text/plain", b"transcript")]
#[case::json("application/json", br#"{"text":"transcript"}"#)]
fn hosted_transcript(#[case] media_type: &'static str, #[case] body: &[u8]) {
    let config = HostedVllmTranscription {
        api_key: String::from("key"),
    };
    let response = UpstreamResponse {
        status: 200,
        headers: http::HeaderMap::from_iter([(
            CONTENT_TYPE,
            http::HeaderValue::from_static(media_type),
        )]),
        body: body.to_vec(),
    };
    let decoded = config.transform_audio_response(&response).unwrap();
    assert_eq!(decoded.text.as_deref(), Some("transcript"));
}
