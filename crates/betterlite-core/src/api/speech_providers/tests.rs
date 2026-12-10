#![cfg(test)]

use betterlite_context::media_config_selection::audio_transcription::AudioTranscriptionConfigTag;
use betterlite_context::media_config_selection::text_to_speech::TextToSpeechConfigTag;
use betterlite_context::non_default_params::Params;
use betterlite_context::non_default_params::mapper::OptionalParamsMapper;
use betterlite_http::client_kind::ClientKind;
use betterlite_models::decisions::Json;
use betterlite_openai::api::speech_provider_contract::SpeechVoice;
use betterlite_openai::openai_base_config::{Headers, Object};
use serde_json::{Number, json};

use super::config_source::SpeechProviderConfigs;
use super::elevenlabs::ElevenLabsSpeechConfig;
use super::mappers::SpeechProviderMappers;
use super::soniox::{DEFAULT_CONFIG, HandlerCall, plan};
use crate::api::speech_call::operations::SpeechMappingOptions;
use crate::api::speech_call::operations::{SpeechConfigOperation, SpeechConfigSource};
use crate::api::transcription_call::call::SuppliedClientKind;

fn headers(pairs: &[(&str, &str)]) -> Headers {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn object(source: &str) -> Object {
    serde_json::from_str(source).expect("a JSON object")
}

fn params(source: &str) -> Params {
    serde_json::from_str(source).expect("JSON params")
}

fn mapped(mapper: &dyn OptionalParamsMapper, source: &str) -> serde_json::Value {
    let mapped = mapper
        .map_openai_params(&params(source), Params::new(), "model", false)
        .expect("mapped params");
    serde_json::to_value(mapped).expect("serialized params")
}

fn options(voice: Option<SpeechVoice>, kwargs: &str) -> SpeechMappingOptions {
    SpeechMappingOptions {
        voice,
        drop_params: false,
        kwargs: object(kwargs),
    }
}

// a matching sync client stays, and an async one is replaced by the handler's own sync client
#[test]
fn soniox_sync_client() {
    let none = Json::Bool(false);
    let kept = plan(HandlerCall {
        atranscription: Some(&none),
        client: Some(SuppliedClientKind::HttpHandler),
        headers: None,
        config: None,
        max_retries: 0,
    });
    assert!(!kept.asynchronous);
    assert_eq!(kept.client, Some(SuppliedClientKind::HttpHandler));
    assert_eq!(kept.client_kind(), Some(ClientKind::Sync));

    let dropped = plan(HandlerCall {
        atranscription: Some(&none),
        client: Some(SuppliedClientKind::AsyncHttpHandler),
        headers: None,
        config: None,
        max_retries: 0,
    });
    assert!(!dropped.asynchronous);
    assert_eq!(dropped.client, None);
    assert_eq!(dropped.client_kind(), None);
}

// an async call keeps only the async HTTP client, and the OpenAI SDK classes never match
#[test]
fn soniox_async_client() {
    let yes = Json::Bool(true);
    let kept = plan(HandlerCall {
        atranscription: Some(&yes),
        client: Some(SuppliedClientKind::AsyncHttpHandler),
        headers: None,
        config: None,
        max_retries: 2,
    });
    assert!(kept.asynchronous);
    assert_eq!(kept.client, Some(SuppliedClientKind::AsyncHttpHandler));
    assert_eq!(kept.client_kind(), Some(ClientKind::Asynchronous));

    let dropped = plan(HandlerCall {
        atranscription: Some(&yes),
        client: Some(SuppliedClientKind::HttpHandler),
        headers: None,
        config: None,
        max_retries: 2,
    });
    assert_eq!(dropped.client, None);

    let openai = plan(HandlerCall {
        atranscription: Some(&yes),
        client: Some(SuppliedClientKind::AsyncOpenAi),
        headers: None,
        config: None,
        max_retries: 2,
    });
    assert_eq!(openai.client, None);
    assert_eq!(openai.client_kind(), None);
}

// only the literal true selects the async path, and the retry argument is carried but never reaches the pipeline
#[test]
fn ignored_max_retries() {
    let integer = Json::Number(Number::from(1_i64));
    let plan = plan(HandlerCall {
        atranscription: Some(&integer),
        client: Some(SuppliedClientKind::HttpHandler),
        headers: None,
        config: None,
        max_retries: 7,
    });
    assert!(!plan.asynchronous);
    assert_eq!(plan.max_retries, 7);

    let absent = plan(HandlerCall {
        atranscription: None,
        client: None,
        headers: None,
        config: None,
        max_retries: 7,
    });
    assert!(!absent.asynchronous);
    assert_eq!(absent.max_retries, 7);
}

// a null headers argument becomes an empty map, and supplied headers are kept as they are
#[test]
fn soniox_headers_and_config() {
    let yes = Json::Bool(true);
    let absent = plan(HandlerCall {
        atranscription: Some(&yes),
        client: None,
        headers: None,
        config: None,
        max_retries: 0,
    });
    assert!(absent.headers.is_empty());
    assert_eq!(absent.config, DEFAULT_CONFIG);

    let supplied = headers(&[("x-soniox", "one")]);
    let kept = plan(HandlerCall {
        atranscription: Some(&yes),
        client: None,
        headers: Some(&supplied),
        config: Some(AudioTranscriptionConfigTag::Deepgram),
        max_retries: 0,
    });
    assert_eq!(
        kept.headers.get("x-soniox").map(String::as_str),
        Some("one")
    );
    assert_eq!(kept.config, AudioTranscriptionConfigTag::Deepgram);
}

// the selector names a config for the two speech providers this composition owns and no other
#[test]
fn speech_config_source_tags() {
    let configs = SpeechProviderConfigs::default();
    assert!(!configs.is_lyria_model("lyria-002"));
    assert!(configs.config(TextToSpeechConfigTag::ElevenLabs).is_some());
    assert!(configs.config(TextToSpeechConfigTag::AWSPolly).is_some());
    assert!(configs.config(TextToSpeechConfigTag::VertexAI).is_none());
    assert!(configs.config(TextToSpeechConfigTag::AzureAVA).is_none());
    assert!(configs.config(TextToSpeechConfigTag::RunwayML).is_none());
    assert!(configs.config(TextToSpeechConfigTag::Minimax).is_none());
    assert!(configs.config(TextToSpeechConfigTag::Mistral).is_none());
    assert!(configs.config(TextToSpeechConfigTag::EdenAI).is_none());
    assert!(
        configs
            .config(TextToSpeechConfigTag::VertexAILyria)
            .is_none()
    );
}

// a named voice, an output format, a speed and a keyword the mapping consumes all land where ElevenLabs sends them
#[test]
fn elevenlabs_maps_body_and_query() {
    let config = ElevenLabsSpeechConfig;
    let (voice, params) = config.map_openai_params(
        "eleven_multilingual_v2",
        object(r#"{"response_format":"mp3","speed":"1.5"}"#),
        &options(
            Some(SpeechVoice::Name(String::from("alloy"))),
            r#"{"stability":0.5}"#,
        ),
    );
    assert_eq!(
        voice,
        Some(SpeechVoice::Name(String::from("21m00Tcm4TlvDq8ikWAM")))
    );
    assert_eq!(
        params.get("__elevenlabs_query_params__"),
        Some(&json!({"output_format": "mp3_44100_128"}))
    );
    assert_eq!(params.get("stability"), Some(&json!(0.5)));
    assert_eq!(params.get("voice_settings"), Some(&json!({"speed": 1.5})));
    assert!(params.get("response_format").is_none());
}

// a dict voice resolves through its own keys, and a missing voice leaves the caller's value untouched
#[test]
fn elevenlabs_resolves_dict_voices() {
    let config = ElevenLabsSpeechConfig;
    let (voice, _params) = config.map_openai_params(
        "eleven_multilingual_v2",
        Object::new(),
        &options(
            Some(SpeechVoice::Options(object(r#"{"voice_id":"custom-id"}"#))),
            "{}",
        ),
    );
    assert_eq!(voice, Some(SpeechVoice::Name(String::from("custom-id"))));

    // without any voice the mapping fails, and the caller's options come back exactly as sent
    let original = object(r#"{"model":"m"}"#);
    let (voice, params) = config.map_openai_params(
        "eleven_multilingual_v2",
        original.clone(),
        &options(None, "{}"),
    );
    assert_eq!(voice, None);
    assert_eq!(params, original);
}

// the config tag decides first, so a provider slug that names one mapper still gets the tag's mapper
#[test]
fn mappers_select_provider_configs() {
    let mappers = SpeechProviderMappers::default();
    assert!(
        mappers
            .select("azure", Some(AudioTranscriptionConfigTag::Soniox))
            .is_some()
    );
    assert!(mappers.select("soniox", None).is_some());
    assert!(mappers.select("nvidia_riva", None).is_some());
    assert!(mappers.select("hosted_vllm", None).is_some());
    assert!(mappers.select("openai", None).is_none());
    assert!(
        mappers
            .select("openai", Some(AudioTranscriptionConfigTag::OpenAIWhisper))
            .is_none()
    );
}

// each provider maps only the OpenAI names it supports and keeps its own spelling of the language
#[test]
fn mappers_map_provider_params() {
    let mappers = SpeechProviderMappers::default();
    assert_eq!(
        mapped(
            &mappers.elevenlabs,
            r#"{"language":"en","temperature":0,"prompt":"x"}"#
        ),
        json!({"language_code": "en", "temperature": 0})
    );
    assert_eq!(
        mapped(&mappers.deepgram, r#"{"language":"en","prompt":"x"}"#),
        json!({"language": "en"})
    );
    assert_eq!(
        mapped(
            &mappers.soniox,
            r#"{"language":"en","response_format":"srt"}"#
        ),
        json!({"language_hints": ["en"], "response_format": "srt"})
    );
    assert_eq!(
        mapped(
            &mappers.riva,
            r#"{"language":"en","timestamp_granularities":["word"]}"#
        ),
        json!({
            "language_code": "en-US",
            "enable_word_time_offsets": true,
            "timestamp_granularities": ["word"],
        })
    );
    assert_eq!(
        mapped(
            &mappers.hosted_vllm,
            r#"{"language":"en","prompt":"x","speed":1}"#
        ),
        json!({"language": "en", "prompt": "x"})
    );
}

// Riva's mapping mutates the options it is handed, so a name it maps onto keeps what was already there
#[test]
fn mappers_keep_optional_params() {
    let mappers = SpeechProviderMappers::default();
    let mapped = mappers
        .riva
        .map_openai_params(
            &params(r#"{"language":"en"}"#),
            params(r#"{"webhook":true}"#),
            "model",
            false,
        )
        .expect("mapped params");
    assert_eq!(
        serde_json::to_value(mapped).expect("serialized params"),
        json!({"webhook": true, "language_code": "en-US"})
    );
}

// the supported lists are the ones the provider configs check against before mapping
#[test]
fn mappers_report_supported_params() {
    let mappers = SpeechProviderMappers::default();
    assert_eq!(
        mappers.elevenlabs.supported_openai_params("model"),
        ["language", "temperature"]
    );
    assert_eq!(
        mappers.deepgram.supported_openai_params("model"),
        ["language"]
    );
    assert_eq!(
        mappers.soniox.supported_openai_params("model"),
        ["language", "response_format"]
    );
    assert_eq!(
        mappers.hosted_vllm.supported_openai_params("model"),
        [
            "language",
            "prompt",
            "response_format",
            "temperature",
            "timestamp_granularities",
        ]
    );
    assert!(
        mappers
            .riva
            .supported_openai_params("model")
            .contains(&String::from("timestamp_granularities"))
    );
}
