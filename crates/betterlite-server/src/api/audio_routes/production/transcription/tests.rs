#![cfg(test)]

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
