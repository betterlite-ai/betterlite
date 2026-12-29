use crate::cost::usage::tiers::resolve_billable_service_tier;
use betterlite_config::sections::mock_response::failure::MockError;
use betterlite_config::sections::mock_response::selection::MockPlan;
use betterlite_config::sections::mock_response::{
    MockChatChoice, MockChatMessage, MockChatObject, MockResponse, MockToolCall, MockUsage,
    UsageDefaults,
};
use betterlite_models::billed_tokens::BilledTokenError;
use betterlite_models::billed_tokens::custom::{CustomTokenUsage, custom_cost};
use betterlite_models::lookup::{info::ModelQuery, resolve::find_info};
use betterlite_models::source::CatalogSnapshot as Catalog;
use betterlite_models::token_rates::{self, base_cost::get_token_base_cost};
use betterlite_models::{off_peak::schema::OffPeakBlock, tiered_pricing::Tier};
use betterlite_openai::chat::response::{
    AssistantMessage, ChatChoice, ChatResponse, ChatUsage, MessageProviderFields,
};
use betterlite_openai::chat::{FunctionCall, ToolCall, choice_finish_reason};
use betterlite_streaming::collected_assembly::assemble_collected;
use betterlite_streaming::collected_assembly::counter::{CollectedCounter, count_messages};
use betterlite_streaming::stream_chunk_shaping::records::{JsonValue, StreamChunk as Chunk};
use betterlite_streaming::stream_usage_assembly::wire::Usage;
use betterlite_streaming::streamed_response_assembly::{records, response::Response};
use betterlite_tokenizer::count::request::Message;
use betterlite_tokenizer::engine::{Engine, assets, tiktoken::TiktokenEngine};
use betterlite_tokenizer::model_capabilities::BEDROCK_NAMES;
use betterlite_tokenizer::selection::openai_tokenizer_encoding_name;
use chrono::DateTime;
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use serde_json::{from_str, from_value, to_value};
use std::collections::BTreeMap;
use std::sync::Arc;
use uuid::Uuid;

// LiteLLM's mock_completion answer when the caller and the operator both leave mock_response unset
pub const DEFAULT_CONTENT: &str = "This is a mock request";
// LiteLLM builds one choice per n before it answers, so a mock caps n instead of allocating billions
pub const MAX_MOCK_CHOICES: u32 = 128;
#[derive(serde::Deserialize)]
struct Prices {
    #[serde(flatten)]
    model: token_rates::ModelInfo,
    #[serde(default)]
    tiered_pricing: Vec<Tier>,
    off_peak_pricing: Option<OffPeakBlock>,
}
fn find_prices(catalog: &Catalog, model: &str, provider: Option<&str>) -> Option<Prices> {
    let query = ModelQuery { model, provider };
    let info = find_info(&catalog.catalog, &BEDROCK_NAMES, &query).ok()??;
    let key = catalog.catalog.lookup.get(&info.key)?;
    from_str(catalog.cost_map.entries.get(key.as_ref())?.get()).ok()
}
type Cost = Result<Option<Decimal>, BilledTokenError>;
pub fn stream_cost(first: &Chunk, usage: &Usage, catalog: &Catalog, tier: Option<&str>) -> Cost {
    let field = |key: &str| first.hidden_params.get(key).and_then(JsonValue::as_str);
    let provider = field("custom_llm_provider");
    let reported = field("provider_response_model");
    let lookup = |model: &str| find_prices(catalog, model, provider);
    let Some(prices) = reported.and_then(lookup).or_else(|| lookup(&first.model)) else {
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
        model: &prices.model,
        tiered_pricing: &prices.tiered_pricing,
        off_peak_pricing: prices.off_peak_pricing.as_ref(),
    };
    let prompt_tokens = usage.prompt_tokens;
    let counts = token_rates::Usage { prompt_tokens };
    bill_usage(usage, get_token_base_cost(&pricing, counts, &context)?)
}
fn bill_usage(usage: &Usage, rates: token_rates::EffectiveRates) -> Cost {
    let read = Some(rates.cache_read_rate);
    let write = Some(rates.cache_creation_rate);
    let fees = Some((rates.input_rate, rates.output_rate, read, write));
    let input = usage.prompt_tokens_details.as_ref();
    let output = usage.completion_tokens_details.as_ref();
    let reasoning = output.and_then(|out| out.reasoning_tokens).unwrap_or(0);
    let text_count = output.and_then(|out| out.text_tokens);
    let remaining = usage.completion_tokens.saturating_sub(reasoning).max(0);
    let reported = text_count.filter(|count| *count != 0).unwrap_or(remaining);
    let tokens = CustomTokenUsage {
        prompt_tokens: usage.prompt_tokens,
        completion_tokens: reported.min(remaining),
        cached_tokens: input.and_then(|details| details.cached_tokens).unwrap_or(0),
        cache_creation_tokens: usage.cache_creation_input_tokens.unwrap_or_default(),
    };
    let billed = custom_cost(tokens, fees, None, None)?;
    let extra = rates.reasoning_rate.checked_mul(Decimal::from(reasoning));
    let cost = billed.and_then(|(prompt, text)| prompt.checked_add(text)?.checked_add(extra?));
    let amount = cost.ok_or(BilledTokenError::Overflow)?;
    Ok((amount > Decimal::ZERO).then_some(amount))
}
#[must_use]
pub fn assembled_usage(
    chunks: &[Chunk],
    messages: &[Message],
    reserved: Option<i64>,
    catalog: &Catalog,
) -> Option<Usage> {
    let first = chunks.first()?;
    let encoding = openai_tokenizer_encoding_name(&first.model, &catalog.catalog);
    let bpe = TiktokenEngine::from_bpe_file(encoding, &assets::bundled(encoding)?).ok()?;
    let engine = Engine::Tiktoken(Arc::new(bpe));
    let counter = CollectedCounter { engine };
    let mut projected: Vec<records::Chunk> = to_value(chunks).and_then(from_value).ok()?;
    projected.first_mut()?.hidden_params = Some(JsonValue::Object(first.hidden_params.clone()));
    let Response::Chat(chat) = assemble_collected(&projected, &counter, first.created).ok()??
    else {
        return None;
    };
    let mut usage = chat.usage;
    if first.usage.is_none() {
        usage.prompt_tokens = reserved
            .or_else(|| count_messages(&counter, &first.model, Some(messages)).ok())
            .unwrap_or_default();
        usage.total_tokens = usage.prompt_tokens.checked_add(usage.completion_tokens)?;
    }
    Some(usage)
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
