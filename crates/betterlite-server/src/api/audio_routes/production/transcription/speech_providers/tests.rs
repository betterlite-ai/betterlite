#![cfg(test)]

#[path = "dispatch_tests.rs"]
mod dispatch_tests;

use betterlite_http::proxy::UpstreamResponse;
use betterlite_openai::api::transcription_contract::{
    AudioFile, AudioTranscriptionData, AudioTranscriptionFileValue,
};
use betterlite_openai::openai_base_config::Object;
use betterlite_provider::api::transcription_contract::AudioTranscriptionConfig;
use betterlite_provider::api::transcription_http::config::{TranscriptionHttpConfig, UrlInput};
use betterlite_provider::dispatch::hosted_vllm::HostedVllmTranscription;

#[test]
fn speech_providers_hosted_vllm_transcription_uses_http_contract() {
    let config = HostedVllmTranscription {
        api_key: String::from("vllm-key"),
    };
    let params = serde_json::from_value::<Object>(serde_json::json!({
        "language": "en",
        "response_format": "json"
    }))
    .expect("the input params are an object");
    let litellm_params = Object::new();
    let url = config
        .complete_transcription_url(&UrlInput {
            api_base: Some("http://vllm"),
            api_key: None,
            model: "whisper-1",
            optional_params: &params,
            litellm_params: &litellm_params,
        })
        .expect("the configured base builds a transcription endpoint");
    assert_eq!(url, "http://vllm/v1/audio/transcriptions");

    let request = config
        .transform_audio_request(
            "whisper-1",
            &AudioFile {
                filename: "sample.wav",
                content: b"audio bytes",
                content_type: "audio/wav",
            },
            &params,
            &litellm_params,
        )
        .expect("the hosted VLLM request is transformed");
    let AudioTranscriptionData::Object(fields) = request.data else {
        panic!("the hosted VLLM request uses multipart fields");
    };
    assert_eq!(fields.get("model"), Some(&serde_json::json!("whisper-1")));
    assert_eq!(fields.get("language"), Some(&serde_json::json!("en")));
    let files = request
        .files
        .expect("the request contains the uploaded file");
    assert_eq!(
        files.get("file"),
        Some(&AudioTranscriptionFileValue::Bytes(b"audio bytes".to_vec()))
    );

    let json_reply = config
        .transform_audio_response(&UpstreamResponse {
            status: 200,
            headers: http::HeaderMap::from_iter([(
                http::header::CONTENT_TYPE,
                http::HeaderValue::from_static("application/json"),
            )]),
            body: br#"{"text":"decoded JSON"}"#.to_vec(),
        })
        .expect("JSON response is decoded");
    assert_eq!(json_reply.text.as_deref(), Some("decoded JSON"));

    let text_reply = config
        .transform_audio_response(&UpstreamResponse {
            status: 200,
            headers: http::HeaderMap::new(),
            body: b"decoded text".to_vec(),
        })
        .expect("plain text response is decoded");
    assert_eq!(text_reply.text.as_deref(), Some("decoded text"));
}

#[test]
fn speech_providers_contract_headers_and_supported_params() {
    use betterlite_core::api::deepgram::transcription::request::DeepgramTranscriptionConfig;
    use betterlite_provider::api::transcription_http::config::{Headers, Validation};
    use betterlite_provider::dispatch::deepgram::DeepgramTranscription;
    use betterlite_provider::dispatch::elevenlabs::ElevenLabsTranscription;
    use secrecy::SecretString;
    use std::collections::BTreeMap;

    let deepgram = DeepgramTranscription {
        settings: DeepgramTranscriptionConfig::from_environment(&BTreeMap::new()),
    };
    let eleven = ElevenLabsTranscription {
        api_key: Some(SecretString::from("fallback")),
        api_base: String::from("http://eleven"),
    };
    let hosted = HostedVllmTranscription {
        api_key: String::from("fallback"),
    };
    assert_eq!(deepgram.supported_openai_params("m"), ["language"]);
    assert_eq!(
        eleven.supported_openai_params("m"),
        ["language", "temperature"]
    );
    assert_eq!(
        hosted.supported_openai_params("m"),
        [
            "language",
            "prompt",
            "response_format",
            "temperature",
            "timestamp_granularities"
        ]
    );
    let headers = Headers::new();
    let optional = Object::new();
    let validation = Validation {
        api_key: Some("explicit"),
        headers: &headers,
        model: "m",
        messages: &[],
        optional_params: &optional,
        litellm_params: &optional,
    };
    assert_eq!(
        eleven
            .validate_environment(&validation)
            .unwrap()
            .get("xi-api-key")
            .map(String::as_str),
        Some("explicit")
    );
    assert_eq!(
        deepgram
            .validate_environment(&validation)
            .unwrap()
            .get("Authorization")
            .map(String::as_str),
        Some("Token explicit")
    );
    assert_eq!(
        hosted
            .validate_environment(&validation)
            .unwrap()
            .get("Authorization")
            .map(String::as_str),
        Some("Bearer explicit")
    );
}

#[test]
fn speech_providers_hosted_json_rejects_malformed_and_empty_replies() {
    let config = HostedVllmTranscription {
        api_key: String::from("key"),
    };
    let malformed = UpstreamResponse {
        status: 200,
        headers: http::HeaderMap::from_iter([(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        )]),
        body: b"invalid json".to_vec(),
    };
    assert!(config.transform_audio_response(&malformed).is_err());
    let empty = UpstreamResponse {
        status: 200,
        headers: http::HeaderMap::new(),
        body: b"{}".to_vec(),
    };
    assert!(config.transform_audio_response(&empty).is_err());
}

#[test]
fn speech_providers_register_family_slugs() {
    use betterlite_provider::provider::{Adapter as _, speech_providers::SpeechProviders};
    assert_eq!(SpeechProviders::from_slug("soniox"), Some(SpeechProviders));
    assert_eq!(SpeechProviders::from_slug("unrecognized"), None);
}

#[test]
fn speech_providers_transcription_numeric_and_timestamp_fields() {
    use super::{granularities, temperature};
    use betterlite_models::model_registration::JsonObject;
    let data: JsonObject =
        serde_json::from_str(r#"{"temperature":2,"timestamp_granularities":["word","segment"]}"#)
            .unwrap();
    assert_eq!(temperature(&data), Some(2));
    assert_eq!(
        granularities(&data),
        Some(vec![String::from("word"), String::from("segment")])
    );
    let absent = JsonObject::new();
    assert_eq!(temperature(&absent), None);
    assert_eq!(granularities(&absent), None);
}

#[test]
fn speech_providers_status_and_slug_selection() {
    use super::super::support::has_slug;
    use super::error::DispatchFailure;
    use betterlite_core::api::transcription_call::error::TranscriptionDispatchError as _;
    assert!(has_slug("soniox/model", &["soniox", "nvidia_riva"]));
    assert!(!has_slug("other/model", &["soniox", "nvidia_riva"]));
    let failure = DispatchFailure::Provider {
        status: Some(429),
        message: String::from("rate limited"),
    };
    assert_eq!(failure.status_code(), Some(429));
    assert_eq!(DispatchFailure::Unsupported.status_code(), None);
}
