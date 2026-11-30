#![cfg(test)]

use std::collections::VecDeque;
use std::io;
use std::str;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_core::cost::recording::{RecordInput, RecordResponse};
use betterlite_core::cost::usage::BillingUsage;
use betterlite_logging::fields::usage::Usage;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_logging::passthrough_logging_state::dispatch::PassThroughLoggingKwargs;
use betterlite_logging::passthrough_stream_logging::object::{
    StreamLoggingObject, StreamLoggingState, StreamSuccessCall, StreamSuccessDispatch,
};
use betterlite_logging::passthrough_stream_logging::types::HandlerOutcome;
use betterlite_models::cost_breakdown::CostBreakdown;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;
use rust_decimal::Decimal;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt;
use tracing_subscriber::fmt::MakeWriter;

use super::super::{LiveCostRecorder, VertexAiLiveInput};

pub(super) struct NoopDispatch;

#[async_trait]
impl StreamSuccessDispatch for NoopDispatch {
    async fn dispatch_success(&self, _call: StreamSuccessCall<'_>) {}
}

pub(super) struct Fixture {
    pub(super) logging_obj: StreamLoggingObject,
    pub(super) kwargs: PassThroughLoggingKwargs,
    pub(super) request_body: JsonMap,
    pub(super) messages: Vec<Json>,
    pub(super) start_time: DateTime<FixedOffset>,
    pub(super) end_time: DateTime<FixedOffset>,
}

pub(super) fn live_fixture(source: &str) -> Fixture {
    Fixture {
        logging_obj: logging_object(),
        kwargs: PassThroughLoggingKwargs::default(),
        request_body: JsonMap::new(),
        messages: frames(source),
        start_time: timestamp("2024-01-01T00:00:00+00:00"),
        end_time: timestamp("2024-01-01T00:01:00+00:00"),
    }
}

pub(super) fn frames(source: &str) -> Vec<Json> {
    serde_json::from_str(source).expect("a valid frame list")
}

pub(super) fn timestamp(text: &str) -> DateTime<FixedOffset> {
    DateTime::parse_from_rfc3339(text).expect("a valid timestamp")
}

pub(super) fn kwargs(entries: &[(&str, Json)]) -> PassThroughLoggingKwargs {
    let mut map = IndexMap::new();
    for (key, value) in entries {
        map.insert((*key).to_owned(), value.clone());
    }
    PassThroughLoggingKwargs { entries: map }
}

pub(super) const fn input<'fixture>(fixture: &'fixture Fixture) -> VertexAiLiveInput<'fixture> {
    VertexAiLiveInput {
        websocket_messages: &fixture.messages,
        logging_obj: &fixture.logging_obj,
        url_route: "/vertex_ai/live",
        start_time: fixture.start_time,
        end_time: fixture.end_time,
        request_body: &fixture.request_body,
        kwargs: &fixture.kwargs,
    }
}

fn logging_init() -> LoggingInit {
    LoggingInit {
        model: String::new(),
        call_type: "pass_through_endpoint".to_owned(),
        start_time: timestamp("2024-01-01T00:00:00+00:00"),
        litellm_call_id: "call-1".to_owned(),
        function_id: "function-1".to_owned(),
        messages: None,
        stream: Some(false),
        litellm_trace_id: Some("trace-1".to_owned()),
        kwargs: IndexMap::new(),
        litellm_params: IndexMap::new(),
        callback_dynamic_params: IndexMap::new(),
        trusted_callback_vars: Vec::new(),
        standard_built_in_tools_params: IndexMap::new(),
        dynamic_callbacks: DynamicCallbacks::default(),
        applied_guardrails: None,
        request_logging: RequestLoggingFlags::default(),
        callback_policy: CallbackPolicy::default(),
    }
}

pub(super) fn logging_object() -> StreamLoggingObject {
    let redactor = Redactor::new(16).expect("a valid redactor");
    let mut context = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut context,
        settings: CorrelationSettings::default(),
    };
    let logging = LoggingState::new(
        logging_init(),
        setup,
        &redactor,
        || "generated-trace".to_owned(),
        || Duration::ZERO,
    )
    .expect("a valid logging state");
    StreamLoggingObject {
        slot: Mutex::new(Some(StreamLoggingState {
            logging,
            correlation: CorrelationContext::default(),
        })),
        dispatch: Arc::new(NoopDispatch),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RecordedTurn {
    pub(super) model: Option<String>,
    pub(super) prompt_tokens: i64,
    pub(super) completion_tokens: i64,
    pub(super) web_search_requests: Option<i64>,
    pub(super) tool_use_tokens: Option<i64>,
}

pub(super) struct FakeCost {
    results: Mutex<VecDeque<(Option<Decimal>, Option<CostBreakdown>)>>,
    calls: Mutex<Vec<RecordedTurn>>,
}

impl FakeCost {
    pub(super) fn new(results: Vec<(Option<Decimal>, Option<CostBreakdown>)>) -> Arc<Self> {
        Arc::new(Self {
            results: Mutex::new(VecDeque::from(results)),
            calls: Mutex::new(Vec::new()),
        })
    }

    pub(super) fn priced(prices: &[Decimal]) -> Arc<Self> {
        let results = prices
            .iter()
            .map(|price| (Some(*price), Some(CostBreakdown::default())))
            .collect();
        Self::new(results)
    }

    pub(super) fn unpriced() -> Arc<Self> {
        Self::new(Vec::new())
    }

    pub(super) fn calls(&self) -> Vec<RecordedTurn> {
        self.calls.lock().expect("the calls lock").clone()
    }
}

impl LiveCostRecorder for FakeCost {
    fn response_cost(&self, log: &mut LoggingState, input: RecordInput<'_>) -> Option<Decimal> {
        self.calls
            .lock()
            .expect("the calls lock")
            .push(recorded(&input));
        let next = self
            .results
            .lock()
            .expect("the results lock")
            .pop_front()
            .unwrap_or((None, None));
        if let Some(breakdown) = next.1 {
            log.cost_breakdown = Some(breakdown);
        }
        next.0
    }
}

fn recorded(input: &RecordInput<'_>) -> RecordedTurn {
    let RecordResponse::Typed { response, .. } = &input.response else {
        panic!("the live session records typed chat responses");
    };
    let BillingUsage::Chat(usage) = &response.usage else {
        panic!("the live session records a chat usage");
    };
    RecordedTurn {
        model: input.litellm_model_name.map(str::to_owned),
        prompt_tokens: usage.prompt_tokens,
        completion_tokens: usage.completion_tokens,
        web_search_requests: detail_count(
            usage.prompt_tokens_details.as_ref(),
            "web_search_requests",
        ),
        tool_use_tokens: detail_count(usage.prompt_tokens_details.as_ref(), "tool_use_tokens"),
    }
}

pub(super) fn detail_count(details: Option<&IndexMap<String, Json>>, name: &str) -> Option<i64> {
    match details?.get(name) {
        Some(Json::Number(number)) => number.as_i64(),
        Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

pub(super) fn result_json(outcome: &HandlerOutcome) -> Json {
    outcome.result.clone().expect("a logged result").into_json()
}

pub(super) fn field<'json>(value: &'json Json, name: &str) -> &'json Json {
    let Json::Object(fields) = value else {
        panic!("the value is an object");
    };
    fields.get(name).expect("the object carries the key")
}

pub(super) fn text<'json>(value: &'json Json, name: &str) -> &'json str {
    match field(value, name) {
        Json::Text(text) => text,
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
            panic!("the field is text")
        }
    }
}

pub(super) fn integer(value: &Json, name: &str) -> i64 {
    match field(value, name) {
        Json::Number(number) => number.as_i64().expect("an integer"),
        Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_) => {
            panic!("the field is a number")
        }
    }
}

pub(super) fn number_text(value: &Json) -> String {
    match value {
        Json::Number(number) => number.to_string(),
        Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_) => {
            panic!("the value is a number")
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl LogBuffer {
    pub(super) fn contents(&self) -> String {
        let bytes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        str::from_utf8(&bytes)
            .expect("the captured log lines are UTF-8")
            .to_owned()
    }
}

impl io::Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for LogBuffer {
    type Writer = Self;

    fn make_writer(&self) -> Self {
        self.clone()
    }
}

pub(super) fn capture_logs(level: tracing::Level) -> (LogBuffer, DefaultGuard) {
    let buffer = LogBuffer::default();
    let subscriber = fmt()
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .with_max_level(level)
        .with_writer(buffer.clone())
        .finish();
    (buffer, set_default(subscriber))
}
