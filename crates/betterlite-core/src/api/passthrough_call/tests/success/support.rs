#![cfg(test)]

use std::sync::{Arc, Mutex, PoisonError, RwLock};

use async_trait::async_trait;
use betterlite_config::sections::logging_privacy::Settings;
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::CorrelationContext;
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_logging::logging_success::ports::{
    StandardPayloadBuilder, StreamAssembler, SuccessClock,
};
use betterlite_logging::logging_success::types::{SuccessMode, SuccessResult};
use betterlite_logging::registry::CallbackRegistry;
use betterlite_models::decisions::Json;
use betterlite_models::provider_defaults_a::policies::MantleEndpoint;
use betterlite_models::resolution::ResolutionRequest;
use betterlite_openai::openai_base_config::Headers;
use betterlite_openai::passthrough::transformation::PassthroughStreamCollector;
use betterlite_openai::passthrough::transformation::types::{
    PassthroughError, PassthroughLogging, PassthroughSigning, PassthroughTarget,
    PassthroughUrlRequest,
};
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;
use tokio::sync::Mutex as AsyncMutex;
use url::Url;

use super::super::support::logging_state;
use crate::api::passthrough_call::aws::{AwsFlavor, AwsPassthrough, AwsReply};
use crate::api::passthrough_call::config::ConfigError;
use crate::api::passthrough_call::success::PassthroughLog;

// What the success handler read and built: the result every dispatch assembles, and every payload the builder built
#[derive(Default)]
pub(super) struct Calls {
    pub(super) results: Mutex<Vec<SuccessResult>>,
    pub(super) responses: Mutex<Vec<Json>>,
}

struct RecordingAssembler(Arc<Calls>);

impl StreamAssembler for RecordingAssembler {
    fn assemble(
        &self,
        _state: &LoggingState,
        result: &SuccessResult,
        _mode: SuccessMode,
    ) -> Option<Json> {
        self.0
            .results
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(result.clone());
        None
    }
}

struct RecordingBuilder(Arc<Calls>);

impl StandardPayloadBuilder for RecordingBuilder {
    fn build(
        &self,
        _state: &LoggingState,
        response: &Json,
        _start_time: DateTime<FixedOffset>,
        _end_time: DateTime<FixedOffset>,
    ) -> Option<StandardLoggingPayload> {
        self.0
            .responses
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(response.clone());
        None
    }
}

struct FixedClock {
    now: DateTime<FixedOffset>,
}

impl SuccessClock for FixedClock {
    fn now(&self) -> DateTime<FixedOffset> {
        self.now
    }
}

// The handler B10185 builds for the server, over fakes that record what a dispatch reads and builds
pub(super) fn success_log() -> (Arc<AsyncMutex<PassthroughLog>>, Arc<Calls>) {
    let calls = Arc::new(Calls::default());
    let handler = OwnedSuccessHandler {
        registry: Arc::new(RwLock::new(CallbackRegistry::new(10))),
        payload_builder: Arc::new(RecordingBuilder(Arc::clone(&calls))),
        stream_assembler: Arc::new(RecordingAssembler(Arc::clone(&calls))),
        clock: Arc::new(FixedClock {
            now: "2024-01-01T00:00:02+00:00".parse().expect("a fixed clock"),
        }),
        excluded_fields: Vec::new(),
        known_callback: Arc::new(|_name: &str| false),
        privacy: Arc::new(Settings::default()),
        cost: None,
    };
    let log = Arc::new(AsyncMutex::new(PassthroughLog {
        state: logging_state(),
        correlation: CorrelationContext::default(),
        success: Some(Arc::new(handler)),
    }));
    (log, calls)
}

// B10166's AWS port for a Bedrock stream, which needs no real credentials to reach a fixture
pub(super) struct BedrockPort {
    pub(super) base: String,
    pub(super) collected: Arc<Mutex<Vec<u8>>>,
}
impl BedrockPort {
    pub(super) fn streamed_bytes(&self) -> Vec<u8> {
        self.collected
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

// The chat.completion body a fixture port logs, carrying the id and model the test reads
pub(super) fn fixture_body(id: &str, model: &str) -> Json {
    let mut body = IndexMap::new();
    body.insert(String::from("id"), Json::Text(String::from(id)));
    body.insert(
        String::from("object"),
        Json::Text(String::from("chat.completion")),
    );
    body.insert(String::from("model"), Json::Text(String::from(model)));
    Json::Object(body)
}
// The port's stream collector answer: the bytes it was fed, and a fixture response recording the target it was made for
struct FixtureCollector {
    collected: Arc<Mutex<Vec<u8>>>,
    model: String,
}
impl PassthroughStreamCollector for FixtureCollector {
    type Logged = Json;

    fn add(&mut self, chunk: &[u8]) {
        self.collected
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(chunk);
    }

    fn build_logged_response(
        &self,
        _logging_obj: &mut dyn PassthroughLogging,
    ) -> Result<Option<Json>, PassthroughError> {
        Ok(Some(fixture_body("port-stream", &self.model)))
    }
}

#[async_trait]
impl AwsPassthrough for BedrockPort {
    fn mantle_endpoint(
        &self,
        _request: &ResolutionRequest<'_>,
    ) -> Result<MantleEndpoint, ConfigError> {
        Err(ConfigError::ValueError {
            message: String::from("bedrock has no mantle endpoint"),
        })
    }

    fn complete_url(
        &self,
        _flavor: AwsFlavor,
        request: &PassthroughUrlRequest<'_>,
    ) -> Result<(Url, String), ConfigError> {
        let complete = format!("{}/{}", self.base, request.target.endpoint);
        let url = Url::parse(&complete).map_err(|error| ConfigError::ValueError {
            message: error.to_string(),
        })?;
        Ok((url, self.base.clone()))
    }

    async fn sign_request(
        &self,
        _flavor: AwsFlavor,
        headers: Headers,
        _context: &PassthroughSigning<'_>,
    ) -> Result<(Headers, Option<Vec<u8>>), ConfigError> {
        Ok((headers, None))
    }

    fn logged_reply(
        &self,
        reply: AwsReply<'_>,
        logging_obj: &mut dyn PassthroughLogging,
    ) -> Option<Json> {
        let state = logging_obj.logging_state()?;
        state
            .model_call_details
            .insert(String::from("port_invoked"), Json::Bool(true));
        let headers = reply
            .headers
            .iter()
            .map(|(name, value)| Json::Text(format!("{name}: {value}")))
            .collect();
        state
            .model_call_details
            .insert(String::from("port_headers"), Json::List(headers));
        Some(fixture_body("port-logged", reply.target.model))
    }

    fn stream_collector<'port>(
        &'port self,
        _flavor: AwsFlavor,
        target: &PassthroughTarget<'_>,
    ) -> Box<dyn PassthroughStreamCollector<Logged = Json> + Send + 'port> {
        Box::new(FixtureCollector {
            collected: Arc::clone(&self.collected),
            model: target.model.to_owned(),
        })
    }
}
