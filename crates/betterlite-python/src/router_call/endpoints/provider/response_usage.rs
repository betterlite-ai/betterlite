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
    JsonShape, decode_responses_stream_value,
};
use betterlite_logging::payload::response::object_field;
use betterlite_models::billed_tokens::custom::{CustomTokenUsage, custom_cost};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_openai::text_completion_transport::stream::TEXT_COMPLETION_PROVIDER;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_streaming::collected_assembly::silent::{NoCosts, silent_hooks};
use betterlite_streaming::stream_usage_assembly::UsageTokenCounter as _;
use betterlite_streaming::streamed_response_assembly::cost::{CostError, CostInput, StreamLogging};
use betterlite_streaming::streamed_response_assembly::{
    Request, records::Chunk, stream_chunk_builder,
};
use betterlite_tokenizer::count::Counter;
use betterlite_tokenizer::count::error::CountError;
use betterlite_tokenizer::count::request::{Message, MessageContent, Part};
use betterlite_tokenizer::count::runtime::runtime_counter;
use betterlite_tokenizer::image::error::ImageError;
use betterlite_tokenizer::image::geometry::high_detail_upper_bound;
use betterlite_tokenizer::image::settings::Settings;
use betterlite_tokenizer::image::tokens::{DEFAULT_BASE_TOKENS, Mode, calculate_img_tokens};
use rust_decimal::Decimal;

use super::{GenericError, convert, error::internal, relay::Relay, text_stream::Output};
use crate::completion::setup::runtime_config;
use crate::responses::session::SessionState;

impl Output {
    pub(super) async fn assemble(&self, history: &[Chunk]) -> Result<Option<Json>, GenericError> {
        let request = Request {
            chunks: Some(history),
            messages: self.prompt.as_deref(),
            count_prompt_tokens: None,
            logging: Some(self.tokens.as_ref()),
            costs: &NoCosts,
            counter: &self.tokens.counter,
            metadata: None,
            now: chrono::Utc::now().timestamp(),
        };
        let hooks = silent_hooks().map_err(internal)?;
        let reply = stream_chunk_builder(&request, &hooks).await;
        reply.map_err(internal)?.as_ref().map(convert).transpose()
    }
}

impl StreamLogging for ResponseTokens {
    fn provider(&self) -> Option<&str> {
        Some(TEXT_COMPLETION_PROVIDER)
    }

    fn response_cost(&self, input: &CostInput<'_>) -> Result<Option<Decimal>, CostError> {
        let metadata = self.catalog.metadata(input.model);
        let matched = metadata.filter(|item| Some(item.provider) == self.provider());
        let rates = matched.and_then(|entry| {
            let prices = &self.catalog.entries.get(entry.model)?.prices.values;
            let prompt = prices.input.input_token?;
            let completion = prices.output.output_token?;
            let read = prices.cache.cache_read_input_token;
            let write = prices.cache.cache_write_input_token;
            Some((prompt, completion, read, write))
        });
        let details = input.usage.prompt_tokens_details.as_ref();
        let written = details.and_then(|block| block.cache_write_tokens);
        let usage = CustomTokenUsage {
            prompt_tokens: input.usage.prompt_tokens,
            completion_tokens: input.usage.completion_tokens,
            cached_tokens: details.and_then(|block| block.cached_tokens).unwrap_or(0),
            cache_creation_tokens: written.unwrap_or(0),
        };
        let billed = custom_cost(usage, rates, None, None).map_err(|error| CostError {
            message: error.to_string(),
        })?;
        Ok(billed.and_then(|(prompt, completion)| prompt.checked_add(completion)))
    }
}

pub(super) struct ResponseTokens {
    pub(super) counter: Counter,
    catalog: Arc<ModelCatalog>,
    tools: Arc<DualLocalCache>,
}

impl ResponseTokens {
    pub(super) fn build(state: &SessionState) -> Result<Self, CountError> {
        let client = Arc::new(state.client.clone());
        let counter = runtime_counter(&runtime_config(), &client, &state.catalog)?;
        Ok(Self {
            counter,
            catalog: Arc::clone(&state.catalog),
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
    #[error(transparent)]
    Image(#[from] ImageError),
    #[error("image URL unavailable")]
    MissingImage,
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
        let counter = &self.counter;
        let model = request.model;
        if let Some(text) = request.text {
            return Ok(counter.count_response_text(model, text).await?);
        }
        let mut messages: Vec<Message> = transcode(request.messages.unwrap_or_default())?;
        let media = media_tokens(&mut messages)?;
        let count = counter.count_messages(model, Some(&messages)).await?;
        Ok(count.checked_add(media).ok_or(CountError::Overflow)?)
    }
}

// Keep role and text accounting in the model tokenizer. Never fetch a remote image to measure it.
fn media_tokens(messages: &mut [Message]) -> Result<i64, EstimateError> {
    let settings = Settings::default();
    let mut total = 0_u64;
    for message in messages {
        let Some(MessageContent::Parts(parts)) = &mut message.content else {
            continue;
        };
        for part in parts {
            let tokens = media_part(part, &settings)?;
            total = total.checked_add(tokens).ok_or(CountError::Overflow)?;
        }
    }
    Ok(i64::try_from(total).map_err(|_error| CountError::Overflow)?)
}

fn media_part(part: &mut Part, settings: &Settings) -> Result<u64, EstimateError> {
    let Part::Block(block) = part else {
        return Ok(0);
    };
    if let Some(Json::Object(file)) = block.fields.get("file") {
        let name = file.get("filename").and_then(JsonShape::optional_str);
        let tokens = match file.get("file_data") {
            Some(Json::Text(data)) if !data.is_empty() => DEFAULT_BASE_TOKENS,
            _ => 0,
        };
        *part = Part::Text(name.unwrap_or_default().to_owned());
        return Ok(tokens);
    }
    let Some(Json::Object(image)) = block.fields.get("image_url") else {
        return Ok(0);
    };
    let url = image
        .get("url")
        .and_then(JsonShape::optional_str)
        .filter(|text| !text.is_empty())
        .ok_or(EstimateError::MissingImage)?;
    let detail = image.get("detail").map(transcode).transpose()?;
    let mode = detail.unwrap_or_default();
    let tokens = if mode == Mode::High && !url.starts_with("data:") {
        high_detail_upper_bound(DEFAULT_BASE_TOKENS, settings)?
    } else {
        calculate_img_tokens(url, mode, DEFAULT_BASE_TOKENS, false, settings)?
    };
    *part = Part::Text(String::new());
    Ok(tokens)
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
