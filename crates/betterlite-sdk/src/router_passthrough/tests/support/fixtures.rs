use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::logging_privacy::Settings as PrivacySettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::ProxyTrust;
use betterlite_core::api::passthrough_call::aws::{AwsFlavor, AwsPassthrough, AwsReply};
use betterlite_core::api::passthrough_call::config::ConfigError;
use betterlite_core::api::passthrough_call::ports::PassthroughPorts;
use betterlite_core::api::passthrough_call::{
    PassthroughCallArgs, PassthroughClient, PassthroughUpload,
};
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::CorrelationSettings;
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_logging::logging_success::ports::{
    StandardPayloadBuilder, StreamAssembler, SuccessClock,
};
use betterlite_logging::logging_success::types::{SuccessMode, SuccessResult};
use betterlite_logging::registry::CallbackRegistry;
use betterlite_models::decisions::Json;
use betterlite_models::provider_defaults_a::policies::MantleEndpoint;
use betterlite_models::resolution::ResolutionRequest;
use betterlite_openai::openai_base_config::{Headers, Object};
use betterlite_openai::passthrough::transformation::PassthroughStreamCollector;
use betterlite_openai::passthrough::transformation::types::{
    PassthroughLogging, PassthroughSigning, PassthroughTarget, PassthroughUrlRequest,
};
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use bytes::Bytes;
use chrono::{DateTime, FixedOffset, Utc};
use indexmap::IndexMap;
use secrecy::SecretString;
use serde_json::Number;
use url::Url;

use super::{API_BASE_VALUE, API_KEY_VALUE, MODEL_VALUE, json_text, minimal_map, pair, text};
use crate::call_setup::RequestMap;
use crate::call_wrapper::ports::{IdSource, WrapperClock};
use crate::router_passthrough::PassthroughRuntime;
use crate::router_passthrough::keys::{CONTENT, CONTENT_TYPE, DATA_BASE64, FIELD, FILENAME, FILES};

// The outbound client the executor is built with; no request leaves it in these tests
pub(crate) fn proxy_client() -> ProxiedClient {
    let policy = Arc::new(
        ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new())
            .expect("the empty proxy policy resolves"),
    );
    ProxiedClient::outbound(&policy).expect("the outbound client builds")
}

pub(crate) fn ports() -> PassthroughPorts {
    PassthroughPorts {
        aws: Arc::new(NoAws),
        counter: CollectedCounter::bundled().expect("the bundled cl100k_base vocabulary loads"),
    }
}

pub(crate) fn fixed_now() -> DateTime<FixedOffset> {
    DateTime::parse_from_rfc3339("2026-01-01T00:00:00+00:00").expect("the fixture time parses")
}

// The hop clock reads the same instant every time, so a test can check what the logging state got
struct FixedHopClock;

impl WrapperClock for FixedHopClock {
    fn now(&self) -> DateTime<FixedOffset> {
        fixed_now()
    }

    fn monotonic(&self) -> Duration {
        Duration::ZERO
    }
}

// The call and trace ids hop_log asks for, in the order it asks
#[derive(Default)]
struct SequenceIds {
    next: AtomicUsize,
}

impl IdSource for SequenceIds {
    fn next_call_id(&self) -> String {
        format!("generated-{}", self.next.fetch_add(1, Ordering::SeqCst))
    }
}

pub(crate) fn runtime() -> PassthroughRuntime {
    PassthroughRuntime {
        correlation: CorrelationSettings::default(),
        clock: Arc::new(FixedHopClock),
        ids: Arc::new(SequenceIds::default()),
    }
}

pub(crate) fn runtime_with(correlation: CorrelationSettings) -> PassthroughRuntime {
    PassthroughRuntime {
        correlation,
        ..runtime()
    }
}

// The AWS port is only reached for Bedrock, so a refusal is enough
struct NoAws;

fn refused() -> ConfigError {
    ConfigError::ValueError {
        message: String::from("the fake AWS port answers nothing"),
    }
}

#[async_trait]
impl AwsPassthrough for NoAws {
    fn mantle_endpoint(
        &self,
        _request: &ResolutionRequest<'_>,
    ) -> Result<MantleEndpoint, ConfigError> {
        Err(refused())
    }

    fn complete_url(
        &self,
        _flavor: AwsFlavor,
        _request: &PassthroughUrlRequest<'_>,
    ) -> Result<(Url, String), ConfigError> {
        Err(refused())
    }

    async fn sign_request(
        &self,
        _flavor: AwsFlavor,
        _headers: Headers,
        _context: &PassthroughSigning<'_>,
    ) -> Result<(Headers, Option<Vec<u8>>), ConfigError> {
        Err(refused())
    }

    fn logged_reply(
        &self,
        _reply: AwsReply<'_>,
        _logging_obj: &mut dyn PassthroughLogging,
    ) -> Option<Json> {
        None
    }

    fn stream_collector<'port>(
        &'port self,
        _flavor: AwsFlavor,
        _target: &PassthroughTarget<'_>,
    ) -> Box<dyn PassthroughStreamCollector<Logged = Json> + Send + 'port> {
        unimplemented!("the passthrough route never collects an AWS stream in these tests")
    }
}

pub(crate) fn success_handler() -> Arc<OwnedSuccessHandler> {
    Arc::new(OwnedSuccessHandler {
        registry: Arc::new(CallbackRegistry::new(64)),
        payload_builder: Arc::new(NoPayload),
        stream_assembler: Arc::new(NoStreams),
        clock: Arc::new(FixedClock),
        excluded_fields: Vec::new(),
        known_callback: Arc::new(|_name: &str| false),
        privacy: PrivacySettings::default(),
    })
}

struct NoPayload;

impl StandardPayloadBuilder for NoPayload {
    fn build(
        &self,
        _state: &LoggingState,
        _response: &Json,
        _start: DateTime<FixedOffset>,
        _end: DateTime<FixedOffset>,
    ) -> Option<StandardLoggingPayload> {
        None
    }
}

struct NoStreams;

impl StreamAssembler for NoStreams {
    fn assemble(
        &self,
        _state: &LoggingState,
        _result: &SuccessResult,
        _mode: SuccessMode,
    ) -> Option<Json> {
        None
    }
}

struct FixedClock;

impl SuccessClock for FixedClock {
    fn now(&self) -> DateTime<FixedOffset> {
        Utc::now().fixed_offset()
    }
}

fn object(pairs: Vec<(&str, JsonValue)>) -> Object {
    pairs
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect()
}

pub(crate) fn minimal_args() -> PassthroughCallArgs {
    PassthroughCallArgs {
        method: String::from("POST"),
        endpoint: String::from("v1/chat/completions"),
        model: String::from(MODEL_VALUE),
        custom_llm_provider: None,
        api_base: None,
        api_key: None,
        request_query_params: None,
        request_headers: None,
        content: None,
        data: None,
        files: None,
        json: None,
        params: None,
        cookies: None,
        client: None,
        extra: Object::new(),
    }
}

// A map carrying the base64 content and the two uploads
pub(crate) fn content_map() -> RequestMap {
    let mut map = minimal_map();
    map.insert(
        String::from(CONTENT),
        Json::Object(IndexMap::from([(
            String::from(DATA_BASE64),
            text("cmF3LWJ5dGVz"),
        )])),
    );
    map.insert(
        String::from(FILES),
        Json::List(vec![
            Json::Object(IndexMap::from([
                (String::from(FIELD), text("file")),
                (String::from(FILENAME), text("a.txt")),
                (String::from(CONTENT_TYPE), text("text/plain")),
                (String::from(DATA_BASE64), text("dXBsb2FkLWE=")),
            ])),
            Json::Object(IndexMap::from([
                (String::from(FIELD), text("file2")),
                (String::from(FILENAME), text("b.bin")),
                (String::from(DATA_BASE64), text("dXBsb2FkLWI=")),
            ])),
        ]),
    );
    map
}

fn upload() -> PassthroughUpload {
    PassthroughUpload {
        field: String::from("file"),
        filename: String::from("a.txt"),
        content_type: Some(String::from("text/plain")),
        bytes: Bytes::from_static(b"upload-a"),
    }
}

fn client_args() -> PassthroughClient {
    PassthroughClient {
        timeout: Duration::from_secs(30),
        connect_timeout: Duration::try_from_secs_f64(2.5).unwrap(),
    }
}

fn temperature_value() -> JsonValue {
    JsonValue::Object(object(vec![(
        "temperature",
        JsonValue::Number(Number::from_f64(0.5).unwrap()),
    )]))
}

pub(crate) fn full_args() -> PassthroughCallArgs {
    let mut extra = Object::new();
    extra.insert(String::from("aws_region_name"), json_text("us-east-1"));
    extra.insert(String::from("model_id"), json_text("model-7"));
    PassthroughCallArgs {
        method: String::from("POST"),
        endpoint: String::from("v1/chat/completions"),
        model: String::from(MODEL_VALUE),
        custom_llm_provider: Some(String::from("caller-provider")),
        api_base: Some(String::from(API_BASE_VALUE)),
        api_key: Some(SecretString::from(API_KEY_VALUE)),
        request_query_params: Some(IndexMap::from([pair("page", "2")])),
        request_headers: Some(vec![pair("x-request", "one")]),
        content: Some(Bytes::from_static(b"raw-bytes")),
        data: Some(object(vec![("field", json_text("value"))])),
        files: Some(vec![upload()]),
        json: Some(temperature_value()),
        params: Some(vec![pair("param", "one")]),
        cookies: Some(vec![pair("session", "one")]),
        client: Some(client_args()),
        extra,
    }
}
