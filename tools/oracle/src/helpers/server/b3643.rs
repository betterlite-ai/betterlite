use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_core::cost::recording::RecordInput;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_logging::passthrough_logging_state::dispatch::PassThroughLoggingKwargs;
use betterlite_logging::passthrough_stream_logging::object::{
    StreamLoggingObject, StreamLoggingState, StreamSuccessCall, StreamSuccessDispatch,
};
use betterlite_logging::passthrough_stream_logging::types::HandlerOutcome;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_server_passthrough::pass_through_logging::vertex_ai_live_logging::{
    LiveCostRecorder, VertexAiLiveInput, VertexAiLiveLogger,
};
use chrono::DateTime;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::Value;

const MODEL: &str = "b3643-live-model";
const LOGGING_INIT: &str = r#"{"model":"","call_type":"pass_through_endpoint","start_time":"2026-01-01T00:00:00+00:00","litellm_call_id":"b3643-call","function_id":"b3643","stream":false}"#;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    websocket_messages: Vec<Json>,
}

#[derive(Serialize)]
struct Answer {
    usage: Option<Value>,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let request_body = JsonMap::new();
        let mut kwargs = PassThroughLoggingKwargs::default();
        kwargs
            .entries
            .insert("model".to_owned(), Json::Text(MODEL.to_owned()));
        let logging_obj = logging_object()?;
        let start_time =
            DateTime::parse_from_rfc3339("2026-01-01T00:00:00+00:00").or_value_error()?;
        let logger = VertexAiLiveLogger::new(Arc::new(Unpriced));
        let outcome = logger.vertex_ai_live_passthrough_handler(VertexAiLiveInput {
            websocket_messages: &input.websocket_messages,
            logging_obj: &logging_obj,
            url_route: "/vertex_ai/live",
            start_time,
            end_time: start_time,
            request_body: &request_body,
            kwargs: &kwargs,
        });
        serde_json::to_value(Answer {
            usage: usage_of(outcome)?,
        })
        .or_value_error()
    }
}

fn usage_of(outcome: HandlerOutcome) -> Result<Option<Value>, Box<HelperError>> {
    let Some(result) = outcome.result else {
        return Ok(None);
    };
    let Json::Object(fields) = result.into_json() else {
        return Ok(None);
    };
    let Some(usage) = fields.get("usage") else {
        return Ok(None);
    };
    serde_json::to_value(usage).or_value_error().map(Some)
}

fn logging_object() -> Result<StreamLoggingObject, Box<HelperError>> {
    let init: LoggingInit = serde_json::from_str(LOGGING_INIT).or_value_error()?;
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).or_value_error()?;
    let mut context = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut context,
        settings: CorrelationSettings::default(),
    };
    let logging = LoggingState::new(
        init,
        setup,
        &redactor,
        || "b3643-trace".to_owned(),
        || Duration::ZERO,
    )
    .or_value_error()?;
    Ok(StreamLoggingObject {
        slot: Mutex::new(Some(StreamLoggingState {
            logging,
            correlation: CorrelationContext::default(),
        })),
        dispatch: Arc::new(NoopDispatch),
    })
}

// Every case here is about usage, so the session prices to nothing and the response carries no cost.
struct Unpriced;

impl LiveCostRecorder for Unpriced {
    fn response_cost(&self, _log: &mut LoggingState, _input: RecordInput<'_>) -> Option<Decimal> {
        None
    }
}

struct NoopDispatch;

#[async_trait]
impl StreamSuccessDispatch for NoopDispatch {
    async fn dispatch_success(&self, _call: StreamSuccessCall<'_>) {}
}
