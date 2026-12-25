use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_core::api::responses_handler::streams::AsyncResponsesEventStream;
use betterlite_core::api::responses_mcp_events::event::{EventField, StreamEvent};
use betterlite_core::api::responses_mcp_results::McpToolResult;
use betterlite_core::api::responses_mcp_stream_round::error::StreamError;
use betterlite_core::api::responses_mcp_stream_round::input::{
    BaseIterator, RoundDeps, RoundInput,
};
use betterlite_core::api::responses_mcp_stream_round::log::{
    RoundDiagnostic, RoundLevel, RoundLog,
};
use betterlite_core::api::responses_mcp_stream_round::provider::{InitialAnswer, InitialProvider};
use betterlite_core::api::responses_mcp_stream_round::round::ResponsesMcpStreamRound;
use betterlite_core::api::responses_mcp_stream_round::step::SuppliedToolRound;
use betterlite_core::api::responses_provider_selection::ParameterMap;
use betterlite_core::api::responses_tool_namespaces::values::Fields;
use betterlite_openai::api::responses_event_records::records::ResponsesAPIStreamingResponse;
use betterlite_openai::api::responses_objects::ResponseOutputItem;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Operation {
    ConstructorDefaultsAndHeaders,
    ListToolsBeforeModel,
    InitialResponseToolCall,
    RoundOutputOffset,
    TerminalDeferred,
    StreamErrorFrame,
}

#[derive(Deserialize)]
pub(crate) struct Input {
    pub(crate) operation: Operation,
    #[serde(default)]
    pub(crate) scenarios: Vec<Scenario>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(crate) struct Scenario {
    pub(crate) params: Option<Value>,
    pub(crate) mcp_tools: Vec<Value>,
    pub(crate) base_events: Option<Vec<Value>>,
    pub(crate) discovery: Vec<Value>,
    pub(crate) advances: Vec<Advance>,
    pub(crate) last_sequence_number: i64,
    pub(crate) emit_error_frame: bool,
    pub(crate) frame_error: Option<Failure>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(crate) struct Advance {
    results: Vec<Value>,
    pending: Vec<Value>,
    follow_up_events: Option<Vec<Value>>,
    failure: Option<Failure>,
}

impl Advance {
    pub(super) fn supplied(&self) -> Result<SuppliedToolRound, Box<HelperError>> {
        let results = parse_all::<McpToolResult>(&self.results)?;
        let pending = parse_all::<ResponseOutputItem>(&self.pending)?;
        let follow_up: Option<Box<dyn AsyncResponsesEventStream<Error = StreamError>>> =
            match &self.follow_up_events {
                Some(values) => Some(Box::new(ScriptedStream::new(parse_all(values)?))),
                None => None,
            };
        let failure = self.failure.as_ref().map(|failure| StreamError {
            status_code: failure.status_code,
            message: failure.message.clone(),
        });
        Ok(SuppliedToolRound {
            results,
            pending_mcp_call_items: pending,
            follow_up,
            failure,
        })
    }
}

#[derive(Deserialize)]
pub(crate) struct Failure {
    pub(super) status_code: Option<u16>,
    pub(super) message: String,
}

#[derive(Clone, Serialize)]
pub(super) struct DiagnosticView {
    pub(super) level: &'static str,
    pub(super) message: String,
}

// Only the two consistency logs the round owns are compared; other diagnostics stay out of the view.
#[derive(Default)]
pub(super) struct RecordingLog(Mutex<Vec<DiagnosticView>>);

impl RecordingLog {
    pub(super) fn diagnostics(&self) -> Vec<DiagnosticView> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl RoundLog for RecordingLog {
    fn record(&self, diagnostic: RoundDiagnostic) {
        if !diagnostic.message.starts_with("Cached response ID: ")
            && !diagnostic.message.starts_with("Updating response ID from ")
        {
            return;
        }
        let level = match diagnostic.level {
            RoundLevel::Debug => "debug",
            RoundLevel::Warning => "warning",
            RoundLevel::Error => "error",
            RoundLevel::Traceback => "traceback",
        };
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(DiagnosticView {
                level,
                message: diagnostic.message,
            });
    }
}

pub(super) fn build_round(
    scenario: &Scenario,
    log: &Arc<RecordingLog>,
) -> Result<ResponsesMcpStreamRound, Box<HelperError>> {
    let params = match scenario.params.as_ref().filter(|value| !value.is_null()) {
        Some(value) => serde_json::from_value(value.clone()).or_value_error()?,
        None => ParameterMap::new(),
    };
    let tools: Vec<Fields> =
        serde_json::from_value(Value::Array(scenario.mcp_tools.clone())).or_value_error()?;
    let base = match &scenario.base_events {
        Some(values) => Some(BaseIterator::Stream(Box::new(ScriptedStream::new(
            parse_all(values)?,
        )))),
        None => None,
    };
    let input = RoundInput {
        base_iterator: base,
        mcp_events: parse_discovery(&scenario.discovery)?,
        tool_server_map: BTreeMap::new(),
        mcp_tools_with_litellm_proxy: tools,
        user_api_key_auth: None,
        original_request_params: params,
        client_side_auth_header_name: String::from("x-mcp-auth"),
    };
    let deps = RoundDeps {
        provider: Arc::new(NeverProvider),
        log: Arc::<RecordingLog>::clone(log),
        ids: Arc::new(|| String::from("fixed")),
    };
    ResponsesMcpStreamRound::new(input, deps).or_config_error()
}

// StreamEvent is Serialize only, so a discovery record becomes the same field map by hand.
fn parse_discovery(values: &[Value]) -> Result<Vec<StreamEvent>, Box<HelperError>> {
    let mut events = Vec::with_capacity(values.len());
    for value in values {
        let Value::Object(fields) = value else {
            return Err(String::from("a discovery record is an object")).or_value_error();
        };
        events.push(StreamEvent {
            fields: fields
                .iter()
                .map(|(name, field_value)| (name.clone(), EventField::Json(field_value.clone())))
                .collect(),
        });
    }
    Ok(events)
}

fn parse_all<T>(values: &[Value]) -> Result<Vec<T>, Box<HelperError>>
where
    T: DeserializeOwned,
{
    values
        .iter()
        .map(|value| serde_json::from_value(value.clone()).or_value_error())
        .collect()
}

pub(super) struct ScriptedStream(Mutex<VecDeque<ResponsesAPIStreamingResponse>>);

impl ScriptedStream {
    pub(super) fn new(events: Vec<ResponsesAPIStreamingResponse>) -> Self {
        Self(Mutex::new(VecDeque::from(events)))
    }
}

#[async_trait]
impl AsyncResponsesEventStream for ScriptedStream {
    type Error = StreamError;

    async fn next_event(&mut self) -> Option<Result<ResponsesAPIStreamingResponse, StreamError>> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .map(Ok)
    }
}

pub(super) struct NeverProvider;

#[async_trait]
impl InitialProvider for NeverProvider {
    async fn create_initial(&self, _params: &ParameterMap) -> Result<InitialAnswer, StreamError> {
        Err(StreamError {
            status_code: None,
            message: String::from("the helper always supplies the base iterator"),
        })
    }
}
