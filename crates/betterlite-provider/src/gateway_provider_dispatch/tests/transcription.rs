use betterlite_http::proxy::outbound::RequestBody;
use betterlite_models::decisions::Json;
use betterlite_openai::api::transcription_contract::{
    AudioTranscriptionFile, AudioTranscriptionFileValue, AudioTranscriptionFiles,
    AudioTranscriptionRequestData,
};
use betterlite_openai::edenai_transcription::form_fields;
use indexmap::IndexMap;
use serde_json::Number;
use url::Url;

use crate::api::transcription_http::config::Headers;
use crate::api::transcription_http::ordered_request;
use crate::api::transcription_http::wire::TranscriptionBody;

#[test]
fn eden_ordered_form_keeps_repeated_fields_and_named_audio() {
    let optional = IndexMap::from([
        (
            "timestamp_granularities".to_owned(),
            Json::List(vec![
                Json::Text("word".to_owned()),
                Json::Text("segment".to_owned()),
            ]),
        ),
        ("language".to_owned(), Json::Text("en".to_owned())),
    ]);
    let file = AudioTranscriptionFile {
        filename: "clip.wav".to_owned(),
        content: vec![0, 255],
        content_type: "audio/wav".to_owned(),
    };
    let request = AudioTranscriptionRequestData {
        data: form_fields("whisper", &optional),
        files: Some(AudioTranscriptionFiles::from([(
            "file".to_owned(),
            AudioTranscriptionFileValue::File(file),
        )])),
        content_type: None,
    };
    let url = Url::parse("https://mock/v3/audio/transcriptions").unwrap();
    let wire = ordered_request(url, Headers::new(), request, None).unwrap();
    let TranscriptionBody::Encoded(RequestBody::Multipart { parts, .. }) = wire.body else {
        panic!("expected multipart");
    };
    assert_eq!(
        parts
            .iter()
            .map(|part| part.name.as_str())
            .collect::<Vec<_>>(),
        [
            "timestamp_granularities",
            "timestamp_granularities",
            "language",
            "model",
            "file"
        ]
    );
    assert_eq!(parts[0].data, b"word");
    assert_eq!(parts[1].data, b"segment");
    assert_eq!(parts[2].data, b"en");
    assert_eq!(parts[3].data, b"whisper");
    assert_eq!(parts[4].file_name.as_deref(), Some("clip.wav"));
    assert_eq!(parts[4].content_type.as_deref(), Some("audio/wav"));
    assert_eq!(parts[4].data, [0, 255]);
}

#[test]
fn eden_native_transcription_selects_whisper_params_without_a_default_format() {
    use betterlite_context::media_config_selection::audio_transcription::AudioTranscriptionConfigTag;
    use betterlite_context::non_default_params::Params;
    use betterlite_core::api::speech_providers::mappers::SpeechProviderMappers;
    use betterlite_models::controls::json_value::JsonValue;
    let params = Params::from([
        ("prompt".to_owned(), JsonValue::Text("hi".to_owned())),
        ("unknown".to_owned(), JsonValue::Null),
    ]);
    let mappers = SpeechProviderMappers::default();
    let mapper = mappers
        .select("edenai", Some(AudioTranscriptionConfigTag::EdenAI))
        .unwrap();
    assert_eq!(
        mapper.supported_openai_params("openai/whisper-1"),
        [
            "language",
            "prompt",
            "response_format",
            "temperature",
            "timestamp_granularities"
        ]
    );
    let mapped = mapper
        .map_openai_params(&params, Params::new(), "openai/whisper-1", false)
        .unwrap();
    assert_eq!(mapped.len(), 1);
    assert_eq!(mapped.get("prompt"), params.get("prompt"));
}

#[test]
fn eden_transcription_assembles_the_request_for_the_native_transport() {
    use crate::gateway_provider_dispatch::media::transcription_request;
    use betterlite_openai::api::audio_file_input::{AudioFile, AuthorizedAudioFiles};
    use betterlite_openai::edenai_common::EdenAiEnv;
    use betterlite_openai::edenai_transcription::PlanInput;
    use secrecy::SecretString;
    use std::collections::BTreeMap;
    use std::io::{self, Read};
    use std::path::Path;
    use std::time::Duration;

    struct MemoryOnly;

    impl AuthorizedAudioFiles for MemoryOnly {
        fn read(&self, _path: &Path) -> io::Result<Vec<u8>> {
            panic!("byte input needs no path")
        }

        fn open(&self, _path: &Path) -> io::Result<Box<dyn Read + Send>> {
            panic!("byte input needs no path")
        }
    }

    let env = EdenAiEnv {
        api_base: Some(String::from("https://mock/v3")),
        api_key: Some(SecretString::from("test-key")),
        global_api_key: None,
    };
    let input = PlanInput {
        model: "openai/whisper-1",
        api_base: None,
        api_key: None,
        headers: &BTreeMap::new(),
        env: &env,
    };
    let timeout = Some(Duration::from_secs(8));
    let wire = transcription_request(
        &input,
        &IndexMap::new(),
        AudioFile::Bytes(b"wave"),
        &MemoryOnly,
        timeout,
    )
    .unwrap();
    assert_eq!(wire.url.as_str(), "https://mock/v3/audio/transcriptions");
    assert_eq!(
        wire.headers.get("authorization").unwrap(),
        "Bearer test-key"
    );
    assert_eq!(wire.timeout, timeout);
    let TranscriptionBody::Encoded(RequestBody::Multipart { parts, .. }) = wire.body else {
        panic!("expected multipart");
    };
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0].name, "model");
    assert_eq!(parts[0].data, b"openai/whisper-1");
    assert_eq!(parts[1].data, b"wave");
}

#[test]
fn eden_transcription_retains_cost_and_upstream_headers_outside_the_reply() {
    use crate::gateway_provider_dispatch::media::transcription_reply;
    use betterlite_http::proxy::UpstreamResponse;
    use betterlite_openai::edenai_common::RESPONSE_COST_HEADER;
    use http::{HeaderMap, HeaderValue};
    let mut headers = HeaderMap::new();
    headers.insert("content-type", HeaderValue::from_static("application/json"));
    headers.insert("x-request-id", HeaderValue::from_static("clip-id"));
    let raw = UpstreamResponse {
        status: 200,
        headers,
        body: br#"{"text":"wave","cost":0,"usage":{"type":"duration","seconds":2}}"#.to_vec(),
    };
    let reply = transcription_reply(&raw).unwrap();
    let additional = reply.provider_headers.additional_headers;
    assert_eq!(
        additional.get(RESPONSE_COST_HEADER),
        Some(&Json::Number(Number::from(0_u32)))
    );
    assert_eq!(
        additional.get("llm_provider-x-request-id"),
        Some(&Json::Text("clip-id".to_owned()))
    );
    assert!(reply.response.extra.contains_key("usage"));
    assert!(!reply.response.extra.contains_key("cost"));
}

#[test]
fn eden_plain_transcription_has_null_usage_and_no_cost() {
    use crate::gateway_provider_dispatch::media::transcription_reply;
    use betterlite_http::proxy::UpstreamResponse;
    use betterlite_openai::edenai_common::RESPONSE_COST_HEADER;
    use http::HeaderMap;
    let raw = UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: b"hello\n".to_vec(),
    };
    let reply = transcription_reply(&raw).unwrap();
    assert_eq!(reply.response.text.as_deref(), Some("hello\n"));
    assert!(reply.response.extra.get("usage").unwrap().is_null());
    assert!(
        !reply
            .provider_headers
            .additional_headers
            .contains_key(RESPONSE_COST_HEADER)
    );
}
