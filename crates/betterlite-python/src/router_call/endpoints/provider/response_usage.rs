mod tests;

use std::{cell::Cell, sync::Arc};

use async_trait::async_trait;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::api::response_synthetic_events::estimate::{
    EstimateRequest, TokenCountRequest, UsageTokenization, estimate_usage_safely,
};
use betterlite_core::api::responses_create_http::service::StreamSetup;
use betterlite_core::api::responses_input_messages::error::InputMessagesError;
use betterlite_core::api::responses_input_messages::input_messages;
use betterlite_core::api::responses_stream_driver::source::{PayloadSource, SourceFailure};
use betterlite_core::api::responses_stream_primitives::decode::{
    JsonShape as _, decode_responses_stream_value,
};
use betterlite_logging::payload::response::object_field;
use betterlite_models::decisions::Json;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_tokenizer::count::Counter;
use betterlite_tokenizer::count::error::CountError;
use betterlite_tokenizer::count::request::{Message, TextInput, TokenRequest};
use betterlite_tokenizer::count::runtime::runtime_counter;

use super::relay::Relay;
use crate::completion::setup::runtime_config;
use crate::responses::session::SessionState;

pub(super) struct ResponseTokens {
    counter: Counter,
    tools: Arc<DualLocalCache>,
}

impl ResponseTokens {
    pub(super) fn build(state: &SessionState) -> Result<Self, CountError> {
        let client = Arc::new(state.client.clone());
        let counter = runtime_counter(&runtime_config(), &client, &state.catalog)?;
        Ok(Self {
            counter,
            tools: Arc::clone(&state.tool_calls),
        })
    }

    pub(super) fn stream(
        self: &Arc<Self>,
        setup: StreamSetup,
        source: Box<dyn PayloadSource>,
    ) -> GenericOutcome {
        // The native request is size-limited before decoding. Drop all metadata and credentials.
        let mut fields = setup.request_data.unwrap_or_default();
        fields.retain(|key, _value| matches!(key.as_str(), "input" | "instructions"));
        let stream = BilledStream {
            source,
            tokens: Arc::clone(self),
            request: Json::Object(fields),
            model: setup.model,
            generated: Some(Generated::default()),
            terminal: Cell::new(None),
        };
        GenericOutcome::Stream(Box::new(Relay::Live(Box::new(stream))))
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum EstimateError {
    #[error(transparent)]
    Input(#[from] InputMessagesError),
    #[error(transparent)]
    Conversion(#[from] ResponseRewriteError),
    #[error(transparent)]
    Tokens(#[from] CountError),
}

#[async_trait]
impl UsageTokenization for ResponseTokens {
    type Error = EstimateError;

    async fn messages(&self, request: &EstimateRequest<'_>) -> Result<Vec<Json>, Self::Error> {
        let input = transcode(request.responses_api_request)?;
        let messages = input_messages(&input, false, ApiLimits::default(), &self.tools)?;
        Ok(transcode(&messages)?)
    }

    async fn count(&self, request: TokenCountRequest<'_>) -> Result<i64, Self::Error> {
        let messages: Option<Vec<Message>> = request.messages.map(transcode).transpose()?;
        let text = request.text.map(|value| TextInput::One(value.to_owned()));
        let input = TokenRequest {
            model: request.model,
            custom_tokenizer: None,
            messages: messages.as_deref(),
            text: text.as_ref(),
            count_response_tokens: Some(request.count_response_tokens),
            tools: None,
            tool_choice: None,
        };
        let count = self.counter.count(&input).await?;
        Ok(i64::try_from(count).map_err(|_error| CountError::Overflow)?)
    }
}

pub(in crate::router_call::endpoints) struct BilledStream {
    source: Box<dyn PayloadSource>,
    tokens: Arc<ResponseTokens>,
    request: Json,
    model: String,
    generated: Option<Generated>,
    pub(super) terminal: Cell<Option<Json>>,
}

#[derive(Default)]
struct Generated {
    text: String,
    arguments: String,
}

impl Generated {
    fn append(&mut self, kind: &str, delta: &str, limit: usize) -> bool {
        let size = self.text.len().saturating_add(self.arguments.len());
        let buffer = match kind {
            "response.output_text.delta" => &mut self.text,
            "response.function_call_arguments.delta"
            | "response.custom_tool_call_input.delta"
            | "response.mcp_call_arguments.delta" => &mut self.arguments,
            _ => return true,
        };
        if size.saturating_add(delta.len()) > limit {
            return false;
        }
        buffer.push_str(delta);
        true
    }
}

impl BilledStream {
    async fn project(&mut self, bytes: &[u8]) -> Option<Vec<u8>> {
        let generated = self.generated.as_mut()?;
        let limits = ApiLimits::default();
        let Json::Object(mut event) = decode_responses_stream_value(bytes, &limits).ok()? else {
            return None;
        };
        let kind = event.get("type")?.optional_str()?;
        if !matches!(kind, "response.completed" | "response.incomplete") {
            if let Some(Json::Text(delta)) = event.get("delta")
                && !generated.append(kind, delta, limits.max_json_bytes)
            {
                // A truncated transcript cannot give an accurate estimate.
                self.generated = None;
            }
            return None;
        }
        let Json::Object(response) = event.get_mut("response")? else {
            return None;
        };
        if !matches!(response.get("usage"), None | Some(Json::Null)) {
            return None;
        }
        let mut output = self.generated.take()?;
        output.text.push_str(&output.arguments);
        let request = EstimateRequest {
            model: &self.model,
            request_input: object_field(&self.request, "input").unwrap_or(&Json::Null),
            responses_api_request: &self.request,
            generated_text: &output.text,
        };
        let usage = estimate_usage_safely(self.tokens.as_ref(), &request).await?;
        response.insert("usage".to_owned(), transcode(&usage).ok()?);
        let billed = serde_json::to_vec(&event).ok()?;
        // Only the provider event is subject to the input limit. Hand its decoded form to the callback once.
        if billed.len() > limits.max_event_bytes {
            self.terminal.set(Some(Json::Object(event)));
        }
        Some(billed)
    }
}

#[async_trait]
impl PayloadSource for BilledStream {
    async fn next_payload(&mut self) -> Option<Result<Vec<u8>, SourceFailure>> {
        let item = self.source.next_payload().await?;
        Some(match item {
            Ok(bytes) => Ok(self.project(&bytes).await.unwrap_or(bytes)),
            Err(error) => Err(error),
        })
    }
}
