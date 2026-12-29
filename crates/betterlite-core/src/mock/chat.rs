use betterlite_config::sections::mock_response::failure::MockError;
use betterlite_config::sections::mock_response::selection::MockPlan;
use betterlite_config::sections::mock_response::{
    MockChatChoice, MockChatMessage, MockChatObject, MockResponse, MockToolCall, MockUsage,
    UsageDefaults,
};
use betterlite_models::billed_tokens::custom::{CustomTokenUsage, custom_cost};
use betterlite_models::catalog::{BundledCatalog, ModelCatalog};
use betterlite_openai::chat::response::{
    AssistantMessage, ChatChoice, ChatResponse, ChatUsage, MessageProviderFields,
};
use betterlite_openai::chat::{FunctionCall, ToolCall, choice_finish_reason};
use betterlite_streaming::collected_assembly::counter::{CollectedCounter, count_messages};
use betterlite_streaming::collected_assembly::silent::{NoCosts, silent_hooks};
use betterlite_streaming::provider_chunk_decode::chunk::ProviderChunk;
use betterlite_streaming::provider_chunk_decode::wrapper::{StreamWrapper, WrapperError};
use betterlite_streaming::stream_chunk_shaping::records::{self, StreamChunk, Usage};
use betterlite_streaming::stream_chunk_shaping::usage_totals::calculate_total_usage;
use betterlite_streaming::streamed_response_assembly::cost::{CostError, CostInput, StreamLogging};
use betterlite_streaming::streamed_response_assembly::response::Response;
use betterlite_streaming::streamed_response_assembly::{Request, stream_chunk_builder};
use betterlite_tokenizer::count::request::Message;
use betterlite_tokenizer::engine::{Engine, assets, tiktoken::TiktokenEngine};
use betterlite_tokenizer::selection::openai_tokenizer_encoding_name;
use futures_util::FutureExt as _;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use serde_json::{from_value, to_value};
use std::{collections::BTreeMap, sync::Arc};
use tokio::task::JoinSet;
use uuid::Uuid;

// LiteLLM's mock_completion answer when the caller and the operator both leave mock_response unset
pub const DEFAULT_CONTENT: &str = "This is a mock request";
// LiteLLM builds one choice per n before it answers, so a mock caps n instead of allocating billions
pub const MAX_MOCK_CHOICES: u32 = 128;

// The mock iterator hands the wrapper a single OpenAI chunk, even when n asks for more.
pub fn supplied_chunk(
    wrapper: &mut StreamWrapper,
    raw: records::JsonValue,
    asynchronous: bool,
) -> Result<Option<StreamChunk>, WrapperError> {
    let mut visible = wrapper.push(&ProviderChunk::Json(Box::new(raw)))?;
    let first = wrapper.shaper.chunks.first();
    let reported = first.and_then(|chunk| chunk.usage.as_ref());
    if let (Some(item), Some(usage)) = (&mut visible, reported) {
        if item.choices.is_empty() {
            item.choices.push(records::StreamChoice::default());
        }
        if !asynchronous {
            let hidden = from_value(to_value(usage)?)?;
            item.hidden_params.insert("usage".to_owned(), hidden);
        }
    }
    Ok(visible)
}
struct MockPricing<'stream>(&'stream StreamChunk, &'stream ModelCatalog);
impl StreamLogging for MockPricing<'_> {
    fn provider(&self) -> Option<&str> {
        self.1.metadata(&self.0.model).map(|entry| entry.provider)
    }
    fn response_cost(&self, input: &CostInput<'_>) -> Result<Option<Decimal>, CostError> {
        let Some(model) = self.1.entries.get(input.model) else {
            return Ok(None);
        };
        let prices = &model.prices.values;
        let (prompt, reply) = (&prices.input, &prices.output);
        let tier = self.0.extra.get("service_tier");
        let rates = match tier.and_then(records::JsonValue::as_str) {
            Some("priority") => prompt.input_token_priority.zip(reply.output_token_priority),
            Some("flex") => prompt.input_token_flex.zip(reply.output_token_flex),
            Some(_) | None => None,
        }
        .or(prompt.input_token.zip(reply.output_token));
        let cache = &prices.cache;
        let read = cache.cache_read_input_token;
        let priced = rates.map(|(i, o)| (i, o, read, cache.cache_write_input_token));
        let details = input.usage.prompt_tokens_details.as_ref();
        let usage = CustomTokenUsage {
            prompt_tokens: input.usage.prompt_tokens,
            completion_tokens: input.usage.completion_tokens,
            cached_tokens: details.and_then(|d| d.cached_tokens).unwrap_or_default(),
            cache_creation_tokens: input.usage.cache_creation_input_tokens.unwrap_or_default(),
        };
        let billed = custom_cost(usage, priced, None, None).map_err(|error| CostError {
            message: error.to_string(),
        })?;
        Ok(billed.and_then(|(a, b)| a.checked_add(b)))
    }
}
pub async fn stream_usage(
    chunks: Vec<StreamChunk>,
    messages: Vec<Message>,
    prompt_tokens: Option<i64>,
) -> Option<Usage> {
    // Building the model vocabulary and counting tokens can occupy a runtime worker for a whole call.
    let mut jobs = JoinSet::new();
    jobs.spawn_blocking(move || {
        assembled_usage(&chunks, &messages, prompt_tokens)
            .unwrap_or_else(|| calculate_total_usage(&chunks))
    });
    jobs.join_next().await?.ok()
}
fn assembled_usage(
    chunks: &[StreamChunk],
    messages: &[Message],
    prompt_tokens: Option<i64>,
) -> Option<Usage> {
    let first = chunks.first()?;
    let model = first.model.as_str();
    let catalog = BundledCatalog::default().get();
    let encoding = openai_tokenizer_encoding_name(model, &catalog);
    let engine = TiktokenEngine::from_bpe_file(encoding, &assets::bundled(encoding)?).ok()?;
    let counter = CollectedCounter {
        engine: Engine::Tiktoken(Arc::new(engine)),
    };
    let count =
        || prompt_tokens.map_or_else(|| count_messages(&counter, model, Some(messages)), Ok);
    let projected: Vec<_> = from_value(to_value(chunks).ok()?).ok()?;
    let request = Request {
        chunks: Some(&projected),
        messages: Some(messages),
        count_prompt_tokens: Some(&count),
        logging: Some(&MockPricing(first, &catalog)),
        costs: &NoCosts,
        counter: &counter,
        metadata: None,
        now: first.created,
    };
    let hooks = silent_hooks().ok()?;
    let built = stream_chunk_builder(&request, &hooks).now_or_never()?;
    match built.ok()?? {
        Response::Chat(chat) => from_value(to_value(chat.usage).ok()?).ok(),
        Response::Text(_) => None,
    }
}

pub enum ChatAnswer<'content> {
    Content(&'content str),
    Object(&'content MockChatObject),
}
// LiteLLM raises a sentinel before it looks at n, and builds every choice in memory after that
pub fn answer<'plan>(plan: &'plan MockPlan<'plan>) -> Result<ChatAnswer<'plan>, MockError> {
    let answer = match plan.response {
        None => ChatAnswer::Content(DEFAULT_CONTENT),
        Some(MockResponse::Text(text)) => match text.as_str() {
            "litellm.RateLimitError" => return Err(MockError::RateLimit),
            "litellm.ContextWindowExceededError" => return Err(MockError::ContextWindowExceeded),
            "litellm.InternalServerError" => return Err(MockError::InternalServerError),
            _ if text.starts_with("Exception: content_filter_policy") => {
                return Err(MockError::ContentFilter);
            }
            _ if text.starts_with("Exception: mock_streaming_error") => {
                return Err(MockError::Streaming);
            }
            _ => ChatAnswer::Content(text),
        },
        Some(MockResponse::Object(object)) => ChatAnswer::Object(object),
        Some(MockResponse::Numbers(_)) => {
            return Err(MockError::WrongType {
                field: "mock_response",
            });
        }
    };
    if let Some(count) = plan.choice_count.filter(|count| *count > MAX_MOCK_CHOICES) {
        return Err(MockError::TooManyChoices {
            count,
            limit: MAX_MOCK_CHOICES,
        });
    }
    Ok(answer)
}

pub fn response(
    plan: &MockPlan<'_>,
    usage: UsageDefaults,
    model: &str,
    id: &str,
    created: u64,
) -> Result<ChatResponse, MockError> {
    match answer(plan)? {
        ChatAnswer::Content(content) => {
            let prompt_tokens = plan.prompt_tokens.unwrap_or(usage.prompt_tokens);
            Ok(object_response(
                &MockChatObject {
                    id: Some(id.to_owned()),
                    created: Some(created),
                    model: Some(model.to_owned()),
                    object: None,
                    system_fingerprint: None,
                    service_tier: None,
                    choices: Some(content_choices(content, plan)?),
                    usage: Some(MockUsage {
                        prompt_tokens,
                        completion_tokens: usage.completion_tokens,
                        total_tokens: prompt_tokens.saturating_add(usage.completion_tokens),
                    }),
                },
                model,
                id,
                created,
            ))
        }
        ChatAnswer::Object(object) => Ok(object_response(object, model, id, created)),
    }
}

fn content_choices(content: &str, plan: &MockPlan<'_>) -> Result<Vec<MockChatChoice>, MockError> {
    let mut choices = (0..plan.choice_count.unwrap_or(1))
        .map(|index| MockChatChoice {
            index,
            message: MockChatMessage {
                role: String::from("assistant"),
                content: Some(content.to_owned()),
                tool_calls: None,
            },
            finish_reason: Some(String::from("stop")),
        })
        .collect::<Vec<_>>();
    // LiteLLM attaches mock_tool_calls to choices[0] only, even when n asks for more
    if let Some(tool_calls) = plan.tool_calls {
        let first = choices
            .first_mut()
            .ok_or(MockError::ToolCallsWithoutChoice)?;
        first.message.tool_calls = Some(tool_calls.to_vec());
    }
    Ok(choices)
}

// ChatCompletionMessageToolCall fills a uuid id and the function type, and a missing argument list is empty
fn wire_tool_call(call: &MockToolCall) -> ToolCall {
    let MockToolCall { id, kind, function } = call;
    ToolCall {
        id: id.clone().unwrap_or_else(|| Uuid::new_v4().to_string()),
        kind: kind.clone().unwrap_or_else(|| String::from("function")),
        function: FunctionCall {
            name: Some(function.name.clone()),
            arguments: function.arguments.clone().unwrap_or_default(),
        },
        passthrough: IndexMap::new(),
    }
}
fn object_response(object: &MockChatObject, model: &str, id: &str, created: u64) -> ChatResponse {
    // an object field wins over the id, timestamp and model LiteLLM generates for a mock
    let identifier = object.id.clone().unwrap_or_else(|| id.to_owned());
    let timestamp = object.created.unwrap_or(created);
    let name = object.model.clone().unwrap_or_else(|| model.to_owned());
    ChatResponse {
        id: identifier,
        object: String::from("chat.completion"),
        created: timestamp,
        model: name,
        choices: object_choices(object),
        usage: object
            .usage
            .as_ref()
            .map_or_else(ChatUsage::default, |usage| ChatUsage {
                passthrough: BTreeMap::new(),
                prompt_tokens: usage.prompt_tokens,
                completion_tokens: usage.completion_tokens,
                total_tokens: usage.total_tokens,
                prompt_tokens_details: None,
                completion_tokens_details: None,
            }),
        system_fingerprint: object.system_fingerprint.clone(),
        service_tier: object.service_tier.clone(),
        extra: IndexMap::new(),
    }
}

fn object_choices(object: &MockChatObject) -> Vec<ChatChoice> {
    let supplied = object.choices.clone();
    let choices = supplied.unwrap_or_else(|| vec![MockChatChoice::default()]);
    choices
        .into_iter()
        .map(|choice| {
            let (finish_reason, native) = choice_finish_reason(choice.finish_reason.as_deref());
            let calls = choice.message.tool_calls.as_deref();
            ChatChoice {
                index: choice.index,
                message: AssistantMessage {
                    role: choice.message.role,
                    content: choice.message.content,
                    tool_calls: calls.map(|tools| tools.iter().map(wire_tool_call).collect()),
                    annotations: None,
                    audio: None,
                    refusal: None,
                    reasoning_content: None,
                    provider_specific_fields: MessageProviderFields::default(),
                },
                finish_reason: Some(finish_reason),
                logprobs: None,
                provider_specific_fields: native,
            }
        })
        .collect()
}

mod tests;
