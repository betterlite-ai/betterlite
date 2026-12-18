use std::str::FromStr as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::sections::logging_privacy::Settings;
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_logging::logging_success::handler::{SuccessHandler, success_handler};
use betterlite_logging::logging_success::ports::{
    StandardPayloadBuilder, StreamAssembler, SuccessClock, SuccessCost,
};
use betterlite_logging::logging_success::types::{SuccessMode, SuccessRequest, SuccessResult};
use betterlite_logging::registry::CallbackRegistry;
use betterlite_models::decisions::Json;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{Value, json};

const TIME: &str = "2024-01-01T00:00:00+00:00";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    kind: Kind,
    #[serde(default)]
    hidden_params: Option<Json>,
    #[serde(default)]
    cache_hit: Option<bool>,
    #[serde(default)]
    existing_cost: Option<Json>,
    #[serde(default)]
    response_headers: Option<Json>,
    #[serde(default)]
    metadata: Option<Json>,
    #[serde(default)]
    calculator_cost: Option<Json>,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Chat,
    Embeddings,
    Dict,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let start = DateTime::parse_from_rfc3339(TIME).or_value_error()?;
        let mut state = state_of(input, start)?;
        let request = SuccessRequest {
            result: result_of(input),
            start_time: Some(start),
            end_time: Some(start),
            cache_hit: input.cache_hit,
            prefer_async_handlers: false,
            standard_logging_object: None,
            guardrail_snapshot: None,
        };
        let cost = Arc::new(RecordingCost {
            answer: calculator_cost(input)?,
            calls: AtomicUsize::new(0),
        });
        let cost_port: Arc<dyn SuccessCost> = Arc::clone(&cost);
        let registry = CallbackRegistry::new(8);
        let builder = NoPayload;
        let assembler = NoAssembler;
        let clock = FixedClock { now: start };
        let known = |_name: &str| false;
        let handler = SuccessHandler {
            registry: &registry,
            payload_builder: &builder,
            stream_assembler: &assembler,
            clock: &clock,
            excluded_fields: &[],
            known_callback: &known,
            privacy: Settings::default(),
            cost: Some(cost_port),
        };
        let mut context = CorrelationContext::default();
        success_handler(&handler, &mut state, &mut context, &request);
        Ok(output_of(&state, cost.calls.load(Ordering::SeqCst)))
    }
}

fn failure(message: String) -> Box<HelperError> {
    Box::new(HelperError {
        class: "ValueError".to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message,
    })
}

fn calculator_cost(input: &Input) -> Result<Option<Decimal>, Box<HelperError>> {
    match &input.calculator_cost {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Number(number)) => Decimal::from_str(&number.to_string())
            .map(Some)
            .map_err(|error| failure(error.to_string())),
        Some(Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
            Err(failure("the calculator cost must be a number".to_owned()))
        }
    }
}

fn result_body(kind: Kind, hidden: Option<&Json>) -> Json {
    let (identifier, object_name, model) = match kind {
        Kind::Chat => ("chatcmpl-1", "chat.completion", "gpt-4o"),
        Kind::Embeddings => ("embedding-1", "list", "text-embedding-3-small"),
        Kind::Dict => ("chatcmpl-1", "chat.completion", "gpt-4o"),
    };
    let mut fields = IndexMap::new();
    fields.insert("id".to_owned(), Json::Text(identifier.to_owned()));
    fields.insert("object".to_owned(), Json::Text(object_name.to_owned()));
    fields.insert("model".to_owned(), Json::Text(model.to_owned()));
    if kind != Kind::Dict
        && let Some(hidden) = hidden
    {
        fields.insert("_hidden_params".to_owned(), hidden.clone());
    }
    Json::Object(fields)
}

fn result_of(input: &Input) -> SuccessResult {
    let value = result_body(input.kind, input.hidden_params.as_ref());
    match input.kind {
        Kind::Chat => SuccessResult::Chat(value),
        Kind::Embeddings => SuccessResult::Embeddings(value),
        Kind::Dict => SuccessResult::Other(value),
    }
}

fn state_of(input: &Input, start: DateTime<FixedOffset>) -> Result<LoggingState, Box<HelperError>> {
    let mut params: IndexMap<String, Json> = IndexMap::new();
    params.insert(
        "metadata".to_owned(),
        input.metadata.clone().unwrap_or(Json::Null),
    );
    let init: LoggingInit = serde_json::from_value(json!({
        "model": "gpt-4o",
        "call_type": "completion",
        "start_time": start.to_rfc3339(),
        "litellm_call_id": "call-1",
        "function_id": "function-1",
        "stream": false,
        "litellm_params": params,
    }))
    .or_value_error()?;
    let mut context = CorrelationContext::default();
    let mut state = LoggingState::new(
        init,
        CorrelationSetup {
            context: &mut context,
            settings: CorrelationSettings::default(),
        },
        &Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).or_config_error()?,
        || "trace-1".to_owned(),
        || Duration::ZERO,
    )
    .or_config_error()?;
    state.model_call_details.insert(
        "response_cost".to_owned(),
        input.existing_cost.clone().unwrap_or(Json::Null),
    );
    state.model_call_details.insert(
        "response_headers".to_owned(),
        input.response_headers.clone().unwrap_or(Json::Null),
    );
    Ok(state)
}

fn hidden_params_of(state: &LoggingState) -> Json {
    let Some(Json::Object(params)) = state.model_call_details.get("litellm_params") else {
        return Json::Null;
    };
    let Some(Json::Object(metadata)) = params.get("metadata") else {
        return Json::Null;
    };
    metadata.get("hidden_params").cloned().unwrap_or(Json::Null)
}

fn output_of(state: &LoggingState, calls: usize) -> Value {
    json!({
        "response_cost": state.model_call_details.get("response_cost"),
        "response_headers": state.model_call_details.get("response_headers"),
        "hidden_params": hidden_params_of(state),
        "calculator_calls": calls,
    })
}

struct RecordingCost {
    answer: Option<Decimal>,
    calls: AtomicUsize,
}

#[async_trait]
impl SuccessCost for RecordingCost {
    async fn response_cost(
        &self,
        _state: &mut LoggingState,
        _result: &SuccessResult,
    ) -> Option<Decimal> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.answer
    }

    fn hidden_cost(&self, _state: &mut LoggingState, _result: &SuccessResult, _cost: Decimal) {}
}

struct NoPayload;

impl StandardPayloadBuilder for NoPayload {
    fn build(
        &self,
        _state: &LoggingState,
        _response: &Json,
        _start_time: DateTime<FixedOffset>,
        _end_time: DateTime<FixedOffset>,
    ) -> Option<StandardLoggingPayload> {
        None
    }
}

struct NoAssembler;

impl StreamAssembler for NoAssembler {
    fn assemble(
        &self,
        _state: &LoggingState,
        _result: &SuccessResult,
        _mode: SuccessMode,
    ) -> Option<Json> {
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
