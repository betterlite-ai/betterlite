#![cfg(test)]

use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::sync::{Arc, Mutex};

use betterlite_config::sections::speech_call::Settings;
use betterlite_context::media_config_selection::audio_transcription::AudioTranscriptionConfigTag;
use betterlite_context::media_config_selection::text_to_speech::TextToSpeechConfigTag;
use betterlite_context::non_default_params::Params;
use betterlite_context::non_default_params::mapper::OptionalParamsMapper;
use betterlite_http::client_kind::ClientKind;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::decisions::Json;
use betterlite_openai::api::speech_provider_contract::SpeechVoice;
use betterlite_openai::files::transport::StreamReply;
use betterlite_openai::openai_base_config::{Headers, Object};
use betterlite_openai::speech::result::SpeechTransport;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use futures_util::StreamExt as _;
use futures_util::stream;
use serde_json::Number;
use tokio::sync::Mutex as AsyncMutex;
use url::Url;

use super::config_source::SpeechProviderConfigs;
use super::elevenlabs::ElevenLabsSpeechConfig;
use super::mappers::SpeechProviderMappers;
use super::operations::ProviderSpeechOperations;
use super::soniox::{DEFAULT_CONFIG, HandlerCall, plan};
use crate::api::runway::tasks::poll::TaskTransport;
use crate::api::runway::video_lifecycle::artifact::ArtifactTransport;
use crate::api::speech_call::operations::SpeechMappingOptions;
use crate::api::speech_call::operations::{SpeechConfigOperation, SpeechConfigSource as _};
use crate::api::speech_call::operations::{
    SpeechOperation, SpeechOperationKind, SpeechOperations as _,
};
use crate::api::transcription_call::call::SuppliedClientKind;

mod live_reads;
mod minimax;
mod runway;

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
fn mapped(mapper: &dyn OptionalParamsMapper, source: &str) -> Params {
    mapper
        .map_openai_params(&params(source), Params::new(), "model", false)
        .expect("mapped params")
}
fn options(voice: Option<SpeechVoice>, kwargs: &str) -> SpeechMappingOptions {
    SpeechMappingOptions {
        voice,
        drop_params: false,
        kwargs: object(kwargs),
    }
}

fn reader(answers: &[(&str, &str)]) -> Arc<RecordingReader> {
    let recording = Arc::new(RecordingReader::default());
    for (name, value) in answers {
        let mut held = recording.answers.lock().unwrap();
        held.insert((*name).to_owned(), (*value).to_owned());
    }
    recording
}

// the reader answers the hosted names, every name when hosted is None, and the live map the rest
fn secrets(
    recording: &Arc<RecordingReader>,
    hosted: Option<&[&str]>,
    map: &[(&str, &str)],
) -> LiveSecrets {
    let environment = map
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<_, _>>();
    let names = hosted.map(|list| list.iter().map(|name| (*name).to_owned()).collect());
    live_with_reader(
        Arc::clone(recording),
        names,
        Arc::new(AsyncMutex::new(environment)),
    )
}

fn reads(recording: &RecordingReader) -> Vec<String> {
    recording.reads.lock().unwrap().clone()
}

// litellm_params holding the call's own base and key, each left out when None
fn call_params(base: Option<&str>, key: Option<&str>) -> Object {
    let mut params = Object::new();
    for (name, value) in [("api_base", base), ("api_key", key)] {
        if let Some(text) = value {
            params.insert(name.to_owned(), serde_json::to_value(text).unwrap());
        }
    }
    params
}

// the text at a path of keys in a sent JSON body
fn sent_text<'body>(body: &'body Object, path: &[&str]) -> Option<&'body str> {
    let (last, sections) = path.split_last()?;
    let mut current = body;
    for section in sections {
        current = current.get(*section)?.as_object()?;
    }
    current.get(*last)?.as_str()
}

struct SpeechRequestCapture {
    request: Mutex<Option<OutboundRequest>>,
}

impl SpeechTransport for SpeechRequestCapture {
    fn send(
        &self,
        request: OutboundRequest,
    ) -> impl Future<Output = Result<StreamReply, TransportError>> + Send {
        *self.request.lock().expect("the request capture lock") = Some(request);
        ready(Ok(StreamReply {
            status: 200,
            headers: http::HeaderMap::new(),
            body: stream::iter([Ok::<Vec<u8>, HttpError>(Vec::new())]).boxed(),
        }))
    }
}

// the ElevenLabs and Polly calls never poll a Runway task or fetch its artifact
impl TaskTransport for SpeechRequestCapture {
    async fn get(
        &self,
        _url: Url,
        _headers: http::HeaderMap,
    ) -> Result<UpstreamResponse, TransportError> {
        panic!("an ElevenLabs or Polly call polled a Runway task");
    }
}

impl ArtifactTransport for SpeechRequestCapture {
    async fn fetch(
        &self,
        _request: OutboundRequest,
        _max_bytes: usize,
    ) -> Result<UpstreamResponse, TransportError> {
        panic!("an ElevenLabs or Polly call fetched a Runway artifact");
    }
}

fn eleven_operation(config: &dyn SpeechConfigOperation) -> SpeechOperation<'_> {
    SpeechOperation {
        kind: SpeechOperationKind::Dispatch,
        provider: String::from("elevenlabs"),
        config: Some(config),
        config_tag: Some(TextToSpeechConfigTag::ElevenLabs),
        model: String::from("eleven_multilingual_v2"),
        input: String::from("hello"),
        voice: Some(SpeechVoice::Name(String::from("voice-id"))),
        optional_params: object(
            r#"{"stability":0.5,"__elevenlabs_query_params__":{"output_format":"pcm_44100"}}"#,
        ),
        litellm_params: object(
            r#"{"__elevenlabs_voice_id__":"voice-id","api_key":"test-elevenlabs-key"}"#,
        ),
        timeout_seconds: 1.0,
        extra_headers: Some(object(r#"{"x-request-id":"speech-test"}"#)),
        api_base: None,
        api_key: None,
        api_version: None,
        organization: None,
        max_retries: 0,
        azure_ad_token: None,
        azure_ad_token_provider: None,
        client: None,
        aspeech: true,
        kwargs: Object::new(),
    }
}

#[tokio::test]
async fn speech_providers_elevenlabs_pcm_output_format_uses_query_only() {
    let transport = SpeechRequestCapture {
        request: Mutex::new(None),
    };
    let settings = Settings::default();
    let secrets = LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(BTreeMap::new())),
    };
    let operations = ProviderSpeechOperations {
        transport: &transport,
        settings: &settings,
        secrets: &secrets,
        environment: &BTreeMap::new(),
        credentials: None,
    };
    let config = ElevenLabsSpeechConfig;
    operations
        .execute(eleven_operation(&config))
        .await
        .expect("the mocked provider answers");
    let request = transport
        .request
        .lock()
        .expect("the request capture lock")
        .take()
        .expect("the provider request was captured");
    assert_eleven_request(request);
}

fn assert_eleven_request(request: OutboundRequest) {
    assert_eq!(
        request.headers.get("xi-api-key").unwrap(),
        "test-elevenlabs-key"
    );
    assert_eq!(request.headers.get("x-request-id").unwrap(), "speech-test");
    assert_eq!(
        request.headers.get("content-type").unwrap(),
        "application/json"
    );
    assert_eq!(
        request
            .url
            .query_pairs()
            .find(|(name, _)| name == "output_format")
            .map(|(_name, value)| value.into_owned()),
        Some(String::from("pcm_44100"))
    );
    let RequestBody::Json(body) = request.body else {
        panic!("the ElevenLabs request body is JSON");
    };
    let payload: Params = serde_json::from_slice(&body).expect("the body is JSON");
    assert_eq!(
        payload.get("stability"),
        params(r#"{"stability":0.5}"#).get("stability")
    );
    assert!(!payload.contains_key("__elevenlabs_query_params__"));
}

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

#[test]
fn ignored_max_retries() {
    let integer = Json::Number(Number::from(1_i64));
    let integer_plan = plan(HandlerCall {
        atranscription: Some(&integer),
        client: Some(SuppliedClientKind::HttpHandler),
        headers: None,
        config: None,
        max_retries: 7,
    });
    assert!(!integer_plan.asynchronous);
    assert_eq!(integer_plan.max_retries, 7);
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

#[test]
fn speech_config_source_tags() {
    let configs = SpeechProviderConfigs::default();
    assert!(!configs.is_lyria_model("lyria-002"));
    assert!(configs.config(TextToSpeechConfigTag::ElevenLabs).is_some());
    assert!(configs.config(TextToSpeechConfigTag::AWSPolly).is_some());
    assert!(configs.config(TextToSpeechConfigTag::Minimax).is_some());
    assert!(configs.config(TextToSpeechConfigTag::RunwayML).is_some());
    assert!(configs.config(TextToSpeechConfigTag::VertexAI).is_none());
    assert!(configs.config(TextToSpeechConfigTag::AzureAVA).is_none());
    assert!(configs.config(TextToSpeechConfigTag::Mistral).is_none());
    assert!(configs.config(TextToSpeechConfigTag::EdenAI).is_none());
    assert!(
        configs
            .config(TextToSpeechConfigTag::VertexAILyria)
            .is_none()
    );
}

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
        object(r#"{"query":{"output_format":"mp3_44100_128"}}"#).get("query")
    );
    assert_eq!(
        params.get("stability"),
        object(r#"{"stability":0.5}"#).get("stability")
    );
    assert_eq!(
        params.get("voice_settings"),
        object(r#"{"voice_settings":{"speed":1.5}}"#).get("voice_settings")
    );
    assert!(params.get("response_format").is_none());
}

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
    let original = object(r#"{"model":"m"}"#);
    let (absent_voice, preserved) = config.map_openai_params(
        "eleven_multilingual_v2",
        original.clone(),
        &options(None, "{}"),
    );
    assert_eq!(absent_voice, None);
    assert_eq!(preserved, original);
}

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

#[test]
fn mappers_map_provider_params() {
    let mappers = SpeechProviderMappers::default();
    assert_eq!(
        mapped(
            &mappers.elevenlabs,
            r#"{"language":"en","temperature":0,"prompt":"x"}"#
        ),
        params(r#"{"language_code":"en","temperature":0}"#)
    );
    assert_eq!(
        mapped(&mappers.deepgram, r#"{"language":"en","prompt":"x"}"#),
        params(r#"{"language":"en"}"#)
    );
    assert_eq!(
        mapped(
            &mappers.soniox,
            r#"{"language":"en","response_format":"srt"}"#
        ),
        params(r#"{"language_hints":["en"],"response_format":"srt"}"#)
    );
    assert_eq!(
        mapped(
            &mappers.riva,
            r#"{"language":"en","timestamp_granularities":["word"]}"#
        ),
        params(
            r#"{"language_code":"en-US","enable_word_time_offsets":true,"timestamp_granularities":["word"]}"#
        )
    );
    assert_eq!(
        mapped(
            &mappers.hosted_vllm,
            r#"{"language":"en","prompt":"x","speed":1}"#
        ),
        params(r#"{"language":"en","prompt":"x"}"#)
    );
}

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
        mapped,
        params(r#"{"webhook":true,"language_code":"en-US"}"#)
    );
}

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
