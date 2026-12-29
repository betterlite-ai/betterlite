use crate::cost::usage::tiers::resolve_billable_service_tier;
use betterlite_config::sections::mock_response::failure::MockError;
use betterlite_config::sections::mock_response::selection::MockPlan;
use betterlite_config::sections::mock_response::{
    MockChatChoice, MockChatMessage, MockChatObject, MockResponse, MockToolCall, MockUsage,
    UsageDefaults,
};
use betterlite_models::billed_tokens::BilledTokenError;
use betterlite_models::billed_tokens::custom::{CustomTokenUsage, custom_cost};
use betterlite_models::catalog::{BundledCatalog, ModelCatalog as Catalog};
use betterlite_models::lookup::{info::ModelQuery, resolve::find_info};
use betterlite_models::token_rates::{self, base_cost::get_token_base_cost};
use betterlite_openai::chat::response::{
    AssistantMessage, ChatChoice, ChatResponse, ChatUsage, MessageProviderFields,
};
use betterlite_openai::chat::{FunctionCall, ToolCall, choice_finish_reason};
use betterlite_streaming::collected_assembly::assemble_collected;
use betterlite_streaming::collected_assembly::counter::{CollectedCounter, count_messages};
use betterlite_streaming::stream_chunk_shaping::records::{self, JsonValue, StreamChunk};
use betterlite_streaming::stream_chunk_shaping::usage_totals::calculate_total_usage;
use betterlite_streaming::stream_usage_assembly::wire::Usage;
use betterlite_streaming::streamed_response_assembly::{records::Chunk, response::Response};
use betterlite_tokenizer::count::request::Message;
use betterlite_tokenizer::engine::{Engine, assets, tiktoken::TiktokenEngine};
use betterlite_tokenizer::model_capabilities::BEDROCK_NAMES;
use betterlite_tokenizer::selection::openai_tokenizer_encoding_name;
use chrono::DateTime;
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use serde_json::{from_value, to_value};
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::task::JoinSet;
use uuid::Uuid;

// LiteLLM's mock_completion answer when the caller and the operator both leave mock_response unset
pub const DEFAULT_CONTENT: &str = "This is a mock request";
// LiteLLM builds one choice per n before it answers, so a mock caps n instead of allocating billions
pub const MAX_MOCK_CHOICES: u32 = 128;
fn find_prices(catalog: &Catalog, query: &ModelQuery<'_>) -> Option<token_rates::ModelInfo> {
    let info = find_info(catalog, &BEDROCK_NAMES, query).ok()??;
    let name = catalog.lookup.get(&info.key)?;
    let entry = catalog.entries.get(name.as_ref())?;
    to_value(&entry.prices.values).and_then(from_value).ok()
}
type Cost = Result<Option<Decimal>, BilledTokenError>;
fn stream_cost(first: &StreamChunk, usage: &Usage, catalog: &Catalog, tier: Option<&str>) -> Cost {
    let meta = &first.hidden_params;
    let provider = meta.get("custom_llm_provider").and_then(JsonValue::as_str);
    let model = first.model.as_str();
    let query = ModelQuery { model, provider };
    let Some(prices) = find_prices(catalog, &query) else {
        return Ok(None);
    };
    let served = first.extra.get("service_tier").and_then(JsonValue::as_str);
    let billable = resolve_billable_service_tier(tier, served);
    let context = token_rates::RequestContext {
        provider,
        service_tier: billable.as_deref(),
        moment: DateTime::from_timestamp_secs(first.created).unwrap_or_default(),
        database: &TimeZoneDatabase::none(),
    };
    let pricing = token_rates::ModelPricing {
        model: &prices,
        tiered_pricing: &[],
        off_peak_pricing: None,
    };
    let prompt_tokens = usage.prompt_tokens;
    let counts = token_rates::Usage { prompt_tokens };
    let rates = get_token_base_cost(&pricing, counts, &context)?;
    let read = Some(rates.cache_read_rate);
    let write = Some(rates.cache_creation_rate);
    let fees = Some((rates.input_rate, rates.output_rate, read, write));
    let details = usage.prompt_tokens_details.as_ref();
    let cached = details.and_then(|prompt| prompt.cached_tokens);
    let tokens = CustomTokenUsage {
        prompt_tokens,
        completion_tokens: usage.completion_tokens,
        cached_tokens: cached.unwrap_or_default(),
        cache_creation_tokens: usage.cache_creation_input_tokens.unwrap_or_default(),
    };
    let billed = custom_cost(tokens, fees, None, None)?;
    Ok(billed.and_then(|(prompt, completion)| prompt.checked_add(completion)))
}
pub async fn stream_usage(
    chunks: Vec<StreamChunk>,
    messages: Vec<Message>,
    prompt_tokens: Option<i64>,
    requested: Option<String>,
) -> Result<Option<records::Usage>, BilledTokenError> {
    let mut jobs = JoinSet::new();
    jobs.spawn_blocking(move || {
        let catalog = BundledCatalog::default().get();
        let assemble = || {
            let first = chunks.first()?;
            let encoding = openai_tokenizer_encoding_name(&first.model, &catalog);
            let bpe = TiktokenEngine::from_bpe_file(encoding, &assets::bundled(encoding)?).ok()?;
            let engine = Engine::Tiktoken(Arc::new(bpe));
            let counter = CollectedCounter { engine };
            let mut projected: Vec<Chunk> = to_value(&chunks).and_then(from_value).ok()?;
            projected.first_mut()?.hidden_params =
                Some(JsonValue::Object(first.hidden_params.clone()));
            let assembled = assemble_collected(&projected, &counter, first.created).ok()??;
            let Response::Chat(chat) = assembled else {
                return None;
            };
            let mut usage = chat.usage;
            if first.usage.is_none() {
                let count = || count_messages(&counter, &first.model, Some(&messages)).ok();
                usage.prompt_tokens = prompt_tokens.or_else(count).unwrap_or_default();
                usage.total_tokens = usage.prompt_tokens.checked_add(usage.completion_tokens)?;
            }
            Some(usage)
        };
        let Some(mut usage) = assemble() else {
            return Ok(chunks.first().map(|_| calculate_total_usage(&chunks)));
        };
        if let (None, Some(first)) = (usage.cost, chunks.first()) {
            let cost = stream_cost(first, &usage, &catalog, requested.as_deref())?;
            usage.cost = cost.filter(|amount| *amount > Decimal::ZERO);
        }
        Ok(to_value(usage).and_then(from_value).ok())
    });
    let result = jobs.join_next().await.and_then(Result::ok);
    result.unwrap_or(Ok(None))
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
    let id = call
        .id
        .clone()
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let kind = call
        .kind
        .clone()
        .unwrap_or_else(|| String::from("function"));
    ToolCall {
        id,
        kind,
        function: FunctionCall {
            name: Some(call.function.name.clone()),
            arguments: call.function.arguments.clone().unwrap_or_default(),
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
    object
        .choices
        .clone()
        .unwrap_or_else(|| vec![MockChatChoice::default()])
        .into_iter()
        .map(|choice| {
            let (finish_reason, native) = choice_finish_reason(choice.finish_reason.as_deref());
            ChatChoice {
                index: choice.index,
                message: AssistantMessage {
                    role: choice.message.role,
                    content: choice.message.content,
                    tool_calls: choice
                        .message
                        .tool_calls
                        .as_deref()
                        .map(|calls| calls.iter().map(wire_tool_call).collect()),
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
