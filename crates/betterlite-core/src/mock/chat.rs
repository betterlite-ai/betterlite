use crate::cost::completion::lookup::{CatalogLookup, LookupSettings};
use crate::cost::{call_price::usage::UsageView, usage::tiers::resolve_billable_service_tier};
use betterlite_config::sections::mock_response::failure::MockError;
use betterlite_config::sections::mock_response::selection::MockPlan;
use betterlite_config::sections::mock_response::{
    MockChatChoice, MockChatMessage, MockChatObject, MockResponse, MockToolCall, MockUsage,
    UsageDefaults,
};
use betterlite_context::bedrock_model::regions::AmazonBedrockGlobalConfig;
use betterlite_models::model_metadata_resolution::names::NameNormalizers;
use betterlite_models::price_lookup::{PriceLookup as _, PriceRecord};
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::source::{CatalogSnapshot as Catalog, CatalogStore as Store};
use betterlite_models::token_cost::{GenericCostRequest, generic_cost_per_token};
use betterlite_models::{billed_tokens::BilledTokenError, tiered_pricing::Tier};
use betterlite_openai::chat::response::{
    AssistantMessage, ChatChoice, ChatResponse, ChatUsage, MessageProviderFields,
};
use betterlite_openai::chat::{FunctionCall, ToolCall, choice_finish_reason};
use betterlite_streaming::collected_assembly::assemble_collected as assemble;
use betterlite_streaming::collected_assembly::counter::{CollectedCounter, count_messages};
use betterlite_streaming::stream_chunk_shaping::records::{JsonValue, StreamChunk as Chunk};
use betterlite_streaming::stream_usage_assembly::wire::Usage;
use betterlite_streaming::streamed_response_assembly::{records, response::Response};
use betterlite_tokenizer::engine::{Engine, assets, tiktoken::TiktokenEngine};
use betterlite_tokenizer::selection::openai_tokenizer_encoding_name;
use betterlite_tokenizer::{count::request::Message, model_capabilities::BEDROCK_NAMES};
use chrono::DateTime;
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
use serde_json::{from_value, to_value};
use std::{collections::BTreeMap, collections::BTreeSet, sync::Arc};
use uuid::Uuid;
// LiteLLM's mock_completion answer when the caller and the operator both leave mock_response unset
pub const DEFAULT_CONTENT: &str = "This is a mock request";
// LiteLLM builds one choice per n before it answers, so a mock caps n instead of allocating billions
pub const MAX_MOCK_CHOICES: u32 = 128;
fn mock_prices(store: Store) -> CatalogLookup {
    let settings = LookupSettings {
        known_model_names: BTreeSet::new(),
        custom_providers: BTreeSet::new(),
        environment: BTreeMap::new(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::default(),
        normalizers: NameNormalizers {
            bedrock_base_model: BEDROCK_NAMES.base_model,
            bedrock_routing_prefix: BEDROCK_NAMES.strip_routing_prefix,
            mantle_region_split: |model| {
                model
                    .split_once('/')
                    .filter(|(head, _)| AmazonBedrockGlobalConfig.get_all_regions().contains(head))
                    .map_or((None, model), |(head, tail)| (Some(head), tail))
            },
        },
    };
    CatalogLookup::live(Arc::new(store), settings)
}
type Cost = Result<(rust_decimal::Decimal, PriceRecord), BilledTokenError>;
// the caller names the reported model it bills and passes that model's registration; request rates apply only as the pair LiteLLM registers
#[derive(Debug, Default)]
pub struct Rates<'tier> {
    pub service_tier: Option<&'tier str>,
    pub reported: Option<&'tier str>,
    pub request: PriceRecord,
    pub registered: PriceRecord,
    pub tiers: Option<Vec<Tier>>,
}
pub fn stream_cost(first: &Chunk, view: &UsageView, store: &Store, rates: Rates<'_>) -> Cost {
    let field = |key: &str| first.hidden_params.get(key).and_then(JsonValue::as_str);
    let provider = field("custom_llm_provider");
    let prices = mock_prices(Store::from(store.load()));
    let lookup = |model: &str| prices.effective_priced_model(model, provider);
    let chosen = rates.reported.and_then(lookup);
    // register_model makes a reported model known; one neither registered nor in the catalog falls back to the requested one
    let registered_only =
        chosen.is_none() && rates.reported.is_some() && !rates.registered.is_empty();
    let matched = chosen.is_some() == rates.reported.is_some() || registered_only;
    let fallback = || lookup(&first.model).filter(|_| !registered_only);
    let mut pricing = chosen.or_else(fallback).unwrap_or_default();
    let has = |key: &str| rates.request.contains_key(key);
    let tokens = has("input_cost_per_token") && has("output_cost_per_token");
    let seconds = has("input_cost_per_second") || has("output_cost_per_second");
    let registered = rates.registered.into_iter().filter(|_| matched);
    pricing.record.extend(registered);
    if tokens || seconds || has("cost_per_second") {
        pricing.record.extend(rates.request);
    }
    let tiers = rates.tiers.filter(|_| matched);
    pricing.tiered_pricing = tiers.unwrap_or(pricing.tiered_pricing);
    let served = first.extra.get("service_tier").and_then(JsonValue::as_str);
    let billable = resolve_billable_service_tier(rates.service_tier, served);
    let request = GenericCostRequest {
        model: &first.model,
        custom_llm_provider: provider,
        usage: &view.cost,
        prompt_extras: &view.extras,
        supplied_pricing: Some(&pricing),
        service_tier: billable.as_deref(),
        data_residency: None,
        vertex_location: None,
        moment: DateTime::from_timestamp_secs(first.created).unwrap_or_default(),
    };
    let cost = generic_cost_per_token(&request, &prices, &TimeZoneDatabase::none())?;
    let total = cost.prompt_cost.checked_add(cost.completion_cost);
    Ok((total.ok_or(BilledTokenError::Overflow)?, pricing.record))
}
pub type Prompt<'messages> = (&'messages [Message], Option<i64>);
#[must_use]
pub fn assembled_usage(chunks: &[Chunk], input: Prompt<'_>, catalog: &Catalog) -> Option<Usage> {
    let first = chunks.first()?;
    let text_model = first.usage.as_ref().map_or(first.model.as_str(), |_| "");
    let encoding = openai_tokenizer_encoding_name(text_model, &catalog.catalog);
    let bpe = TiktokenEngine::from_bpe_file(encoding, &assets::bundled(encoding)?).ok()?;
    let engine = Engine::Tiktoken(Arc::new(bpe));
    let counter = CollectedCounter { engine };
    let mut projected: Vec<records::Chunk> = to_value(chunks).and_then(from_value).ok()?;
    projected.first_mut()?.hidden_params = Some(JsonValue::Object(first.hidden_params.clone()));
    let Response::Chat(chat) = assemble(&projected, &counter, first.created).ok()?? else {
        return None;
    };
    let mut usage = chat.usage;
    if first.usage.is_none() {
        if let Some(text) = &chat.choices.first()?.message.reasoning_content {
            let tokens = CollectedCounter::bundled()?.engine.encode(text).ok()?;
            let reasoning = i64::try_from(tokens.len()).ok()?;
            let details = usage.completion_tokens_details.as_mut()?;
            details.reasoning_tokens = Some(reasoning);
            usage.completion_tokens = details.text_tokens?.checked_add(reasoning)?;
        }
        usage.prompt_tokens = input.1.unwrap_or_else(|| {
            count_messages(&counter, &first.model, Some(input.0)).unwrap_or_default()
        });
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
    let given = call.id.clone();
    let kind = call.kind.clone().unwrap_or_else(|| "function".to_owned());
    ToolCall {
        id: given.unwrap_or_else(|| Uuid::new_v4().to_string()),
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
