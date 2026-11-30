use std::sync::Arc;

use betterlite_core::cost::recording::RecordInput;
use betterlite_logging::fields::usage::Usage;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::passthrough_logging_state::dispatch::PassThroughLoggingKwargs;
use betterlite_logging::passthrough_logging_state::response::PassThroughResponse;
use betterlite_logging::passthrough_stream_logging::object::StreamLoggingObject;
use betterlite_logging::passthrough_stream_logging::types::HandlerOutcome;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use chrono::{DateTime, FixedOffset};
use rust_decimal::Decimal;
use thiserror::Error;

mod cost;
mod metadata;
mod response;
mod tests;
mod turns;
mod usage;

pub const DEFAULT_MODEL: &str = "gemini-2.0-flash-live-preview-04-09";
const DEFAULT_PROVIDER: &str = "vertex_ai";

// B1717's _response_cost_calculator, reached with the call's own logging state and the typed response.
pub trait LiveCostRecorder: Send + Sync {
    fn response_cost(&self, log: &mut LoggingState, input: RecordInput<'_>) -> Option<Decimal>;
}

pub struct VertexAiLiveLogger {
    cost: Arc<dyn LiveCostRecorder>,
}

#[derive(Clone, Copy)]
pub struct VertexAiLiveInput<'input> {
    pub websocket_messages: &'input [Json],
    pub logging_obj: &'input StreamLoggingObject,
    pub url_route: &'input str,
    pub start_time: DateTime<FixedOffset>,
    pub end_time: DateTime<FixedOffset>,
    pub request_body: &'input JsonMap,
    pub kwargs: &'input PassThroughLoggingKwargs,
}

#[derive(Debug, Error)]
pub(crate) enum VertexAiLiveError {
    #[error("the {field} token count is not an integer")]
    CountNotInteger { field: &'static str },
    #[error("the {field} modality is not a string")]
    ModalityNotString { field: &'static str },
    #[error("the {field} token counts overflow")]
    CountOverflow { field: &'static str },
    #[error("the token totals overflow")]
    TotalsOverflow,
    #[error("the session cost overflows")]
    CostOverflow,
}

impl VertexAiLiveLogger {
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - the task names this constructor for the runtime builder
    pub const fn new(cost: Arc<dyn LiveCostRecorder>) -> Self {
        Self { cost }
    }

    #[must_use]
    // ast-grep-ignore: no-long-names - B3643 fixes this public name for B3606
    pub fn vertex_ai_live_passthrough_handler(
        &self,
        input: VertexAiLiveInput<'_>,
    ) -> HandlerOutcome {
        self.handle(&input).unwrap_or_else(|error| {
            tracing::error!("Error in Vertex AI Live API passthrough handler: {error}");
            HandlerOutcome {
                result: None,
                kwargs: input.kwargs.clone(),
            }
        })
    }

    fn handle(&self, input: &VertexAiLiveInput<'_>) -> Result<HandlerOutcome, VertexAiLiveError> {
        let request = ResolvedRequest {
            model: requested_model(input.kwargs),
            provider: requested_provider(input.kwargs),
        };
        tracing::debug!(
            "Vertex AI Live API model: {}, custom_llm_provider: {}",
            request.model,
            match &request.provider {
                Json::Text(text) => text.as_str(),
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
                    "non-string"
                }
            }
        );
        let Some(session) = usage::session_usage(input.websocket_messages)? else {
            tracing::warn!("No usage metadata found in Vertex AI Live API WebSocket messages");
            return Ok(HandlerOutcome {
                result: None,
                kwargs: input.kwargs.clone(),
            });
        };
        let response_cost = cost::session_cost(
            input.websocket_messages,
            &request.model,
            input.logging_obj,
            self.cost.as_ref(),
        )?;
        Ok(priced_outcome(input, request, response_cost, &session))
    }
}

struct ResolvedRequest {
    model: String,
    provider: Json,
}

fn priced_outcome(
    input: &VertexAiLiveInput<'_>,
    request: ResolvedRequest,
    response_cost: Option<Decimal>,
    session: &Usage,
) -> HandlerOutcome {
    let response = response::stand_in(input.start_time, &request.model, session, response_cost);
    let mut kwargs = input.kwargs.clone();
    kwargs
        .entries
        .insert("model".to_owned(), Json::Text(request.model.clone()));
    kwargs
        .entries
        .insert("custom_llm_provider".to_owned(), request.provider);
    tracing::debug!(
        "Vertex AI Live API passthrough cost tracking - Model: {}, Prompt tokens: {} {:?}, Completion tokens: {} {:?}",
        safe_model(&request.model),
        session.prompt_tokens,
        session.prompt_tokens_details,
        session.completion_tokens,
        session.completion_tokens_details,
    );
    HandlerOutcome {
        result: Some(PassThroughResponse::ModelResponse(response)),
        kwargs,
    }
}

fn requested_model(kwargs: &PassThroughLoggingKwargs) -> String {
    match kwargs.entries.get("model") {
        Some(Json::Text(model)) => model.clone(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => DEFAULT_MODEL.to_owned(),
    }
}

fn requested_provider(kwargs: &PassThroughLoggingKwargs) -> Json {
    kwargs
        .entries
        .get("custom_llm_provider")
        .cloned()
        .unwrap_or_else(|| Json::Text(DEFAULT_PROVIDER.to_owned()))
}

// LiteLLM redacts a model name that could forge a log line before writing the debug line.
fn safe_model(model: &str) -> &str {
    let safe = !model.is_empty()
        && model.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-' | ':')
        });
    if safe { model } else { "[REDACTED]" }
}
