use std::future;
use std::time::Duration;

use betterlite_core::api::vector_store_http_write::error::ClientError;
use betterlite_core::api::vector_store_http_write::service::{
    ClientSource, WriteRequest, WriteTransport,
};
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::RequestBody;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_openai::api::speech_provider_contract::SpeechVoice;
use betterlite_openai::edenai_common::EdenAiEnv;
use betterlite_openai::edenai_speech::SpeechReply;
use betterlite_openai::openai_base_config::Object;
use http::{HeaderMap, HeaderValue, Method};
use rust_decimal::Decimal;
use secrecy::SecretString;

use super::super::speech::{Prepared, prepare};
use super::support::{logging, redactor};
use crate::api::speech_http::error::SpeechError;
use crate::api::speech_http::{SpeechCall, SpeechParams};
use crate::api::speech_provider_contract::{
    SpeechHeaders, SpeechMappingOptions, SpeechRequestInput, TextToSpeechConfig,
};

#[test]
fn eden_speech_prefers_the_selected_config_and_omits_a_mapping_voice() {
    let params = SpeechParams {
        api_key: None,
        api_base: None,
        ssl_verify: None,
    };
    let options = Object::new();
    let call = || SpeechCall {
        model: "openai/tts-1",
        input: "hello",
        voice: None,
        optional_params: &options,
        litellm_params: &options,
        extra_headers: None,
        params: &params,
        timeout: None,
    };
    let env = EdenAiEnv {
        api_key: Some(SecretString::from("eden-key")),
        api_base: Some(String::from("https://mock/v3")),
        global_api_key: None,
    };
    let voice = SpeechVoice::Name(String::from("alloy"));
    let first = prepare(call(), Some(&voice), None, &env).unwrap();
    assert_eq!(first.call.voice, Some("alloy"));
    let selected = first.config();
    assert_eden_speech_mapping(selected);
    let empty = EdenAiEnv::default();
    let mapping = SpeechVoice::Options(Object::new());
    let second = prepare(call(), Some(&mapping), Some(selected), &empty).unwrap();
    assert_eq!(second.call.voice, None);
    assert_eden_config(&second, &options);
    assert!(prepare(call(), None, None, &empty).is_err());
}

fn assert_eden_config(prepared: &Prepared<'_>, options: &Object) {
    let config = prepared.config();
    let headers = config.validate_environment(&SpeechHeaders::new(), "openai/tts-1", None, None);
    assert_eq!(headers.get("Authorization").unwrap(), "Bearer eden-key");
    assert_eq!(headers.get("Content-Type").unwrap(), "application/json");
    assert_eq!(
        config.complete_url("openai/tts-1", None, options).unwrap(),
        "https://mock/v3/audio/speech"
    );
    let body = config.speech_request(&SpeechRequestInput {
        model: prepared.call.model,
        input: prepared.call.input,
        voice: prepared.call.voice,
        optional_params: options,
        litellm_params: options,
        headers: &headers,
    });
    let fields = body.dict_body.unwrap();
    assert!(!fields.contains_key("voice"));
    assert_eq!(fields.get("input").unwrap(), "hello");
}

fn assert_eden_speech_mapping(config: &dyn TextToSpeechConfig) {
    let model = "openai/tts-1";
    assert_eq!(
        config.supported_openai_params(model),
        ["voice", "response_format", "speed", "instructions"],
    );
    let options = SpeechMappingOptions {
        voice: Some(SpeechVoice::Name("alloy".to_owned())),
        drop_params: true,
        kwargs: Object::new(),
    };
    let params: Object = serde_json::from_str(r#"{"extension":"preserve"}"#).unwrap();
    let mapped = config.map_openai_params(model, params.clone(), &options);
    assert_eq!(mapped, (Some("alloy".to_owned()), params));
}

#[derive(Clone, Copy)]
struct SpeechUpstream {
    status: u16,
    ssl_verify: Option<bool>,
}

impl ClientSource for SpeechUpstream {
    type Client = Self;

    fn client(&self, ssl_verify: Option<bool>) -> Result<Self, ClientError> {
        Ok(Self {
            ssl_verify,
            ..*self
        })
    }
}

impl WriteTransport for SpeechUpstream {
    fn default_timeout(&self) -> Duration {
        Duration::from_secs(30)
    }

    fn send(
        &self,
        request: WriteRequest,
    ) -> impl Future<Output = Result<UpstreamResponse, TransportError>> + Send {
        assert_eq!(self.ssl_verify, Some(true));
        assert_eq!(request.method, Method::POST);
        assert_eq!(request.url.as_str(), "https://mock/v3/audio/speech");
        assert_eq!(request.timeout, Some(Duration::from_secs(5)));
        assert_eq!(request.headers["authorization"], "Bearer global-key");
        assert_eq!(request.headers["content-type"], "application/json");
        assert_eq!(request.headers["x-trace"], "speech-call");
        let RequestBody::Json(payload) = request.body else {
            panic!("expected a JSON speech request");
        };
        let body: Object = serde_json::from_slice(&payload).unwrap();
        let expected: Object = serde_json::from_str(
            r#"{"model":"openai/tts-1","input":"hello","voice":"alloy","response_format":"mp3","speed":2}"#,
        )
        .unwrap();
        assert_eq!(body, expected);
        let mut headers = HeaderMap::new();
        headers.insert("content-type", HeaderValue::from_static("audio/mpeg"));
        headers.insert("x-edenai-cost", HeaderValue::from_static("0.125"));
        let bytes = if self.status == 200 {
            b"ID3\0\xff".to_vec()
        } else {
            b"quota exhausted".to_vec()
        };
        future::ready(Ok(UpstreamResponse {
            status: self.status,
            headers,
            body: bytes,
        }))
    }
}

async fn speech_reply(status: u16) -> Result<SpeechReply, SpeechError> {
    let extra = SpeechHeaders::from([("x-trace".to_owned(), "speech-call".to_owned())]);
    let params = SpeechParams {
        api_key: None,
        api_base: None,
        ssl_verify: Some(true),
    };
    let call = SpeechCall {
        model: "openai/tts-1",
        input: "hello",
        voice: None,
        optional_params: &serde_json::from_str(r#"{"response_format":"mp3","speed":2}"#).unwrap(),
        litellm_params: &Object::new(),
        extra_headers: Some(&extra),
        params: &params,
        timeout: Some(Duration::from_secs(5)),
    };
    let settings = EdenAiEnv {
        api_key: Some(SecretString::from("env-key")),
        api_base: Some("https://mock/v3/".to_owned()),
        global_api_key: Some(SecretString::from("global-key")),
    };
    let voice = SpeechVoice::Name("alloy".to_owned());
    let prepared = prepare(call, Some(&voice), None, &settings).unwrap();
    let masker = redactor();
    let (mut state, env) = logging(&masker);
    let mut log = LogContext {
        state: &mut state,
        env: &env,
    };
    prepared
        .dispatch(
            &SpeechUpstream {
                status,
                ssl_verify: None,
            },
            &mut log,
        )
        .await
}

#[tokio::test]
async fn eden_speech_dispatch_preserves_binary_audio_and_header_cost() {
    let reply = speech_reply(200).await.unwrap();
    assert_eq!(reply.content.body, b"ID3\0\xff");
    assert_eq!(reply.content.headers["content-type"], "audio/mpeg");
    assert_eq!(reply.response_cost, Some(Decimal::new(125, 3)));
}

#[tokio::test]
async fn eden_speech_dispatch_rejects_an_error_before_wrapping_audio() {
    let Err(SpeechError::Provider(failure)) = speech_reply(429).await else {
        panic!("expected a provider error");
    };
    assert_eq!(failure.status_code, 429);
    assert_eq!(failure.message, "quota exhausted");
    assert!(!failure.status_code_is_synthesized);
}
