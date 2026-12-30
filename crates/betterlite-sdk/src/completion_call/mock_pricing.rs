use super::{error::CompletionCallError, request::pricing_tiers};
use crate::completion_request::error::CompletionRequestError;
use crate::completion_request::{args::JsonObject, call::MockCall, ports::PricingRegistration};
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::cost::{call_price::usage::UsageView, completion::usage::pricing};
use betterlite_core::mock::chat::{Rates, assembled_usage as assemble, stream_cost};
use betterlite_logging::fields::usage::parse::usage_from_mapping;
use betterlite_models::model_registration::merge::update_dictionary;
use betterlite_models::price_fields::{PriceFields, nested::SearchContextPricing as Sizes};
use betterlite_models::request_pricing::entry::{build_custom_pricing_entry, router_deployment_id};
use betterlite_models::tool_fees::model_info::{Rate, SearchContextRates, ToolModelInfo};
use betterlite_models::tool_fees::scalar::web_search_rate;
use betterlite_models::tool_signals::kwargs::{WebSearchOptions as Search, get_web_search_options};
use betterlite_models::{billed_tokens::BilledTokenError as CostError, tiered_pricing::Scalar};
use betterlite_models::{catalog::CatalogEntry as Entry, decisions::Json};
use betterlite_models::{cost_usage::CostUsage, metadata::vendor::WebSearchBillingUnit as Unit};
use betterlite_models::{source::CatalogStore as Store, token_cost::prompt_overlap::PromptExtras};
use betterlite_openai::groq_cost::{ServerToolUse, web_search_cost};
use betterlite_streaming::stream_chunk_shaping::records::{self, JsonValue, StreamChunk as Chunk};
use betterlite_streaming::stream_chunk_shaping::usage_totals::calculate_total_usage;
use betterlite_streaming::stream_usage_assembly::wire::Usage;
use rust_decimal::Decimal;
use serde_json::{Number, from_value, to_value};
use tokio::task::JoinSet;
const TIMED_RATES: [&str; 3] = [
    "input_cost_per_second",
    "output_cost_per_second",
    "cost_per_second",
];
const TOOL_RATES: [&str; 2] = [
    "search_context_cost_per_query",
    "google_maps_grounding_cost_per_query",
];
const SEARCH_SIZES: [&str; 3] = [
    "search_context_size_low",
    "search_context_size_medium",
    "search_context_size_high",
];
// a Router call carrying prices bills its deployment entry when that entry prices anything, else the shared model key
fn billed_entries(
    call: &MockCall,
    provider: &str,
    pricing: &dyn PricingRegistration,
) -> (JsonObject, JsonObject, bool) {
    let kwargs = &call.call.kwargs;
    let request = build_custom_pricing_entry(provider, kwargs, None);
    let mut registered = pricing.registered_pricing(&format!("{provider}/{}", call.call.model));
    let mut custom = request.keys().any(|key| key != "litellm_provider");
    if let Ok(Some(id)) = router_deployment_id(kwargs) {
        let mut deployment = JsonObject::new();
        if let Some(Json::Object(info)) = kwargs.get("model_info") {
            deployment.extend(build_custom_pricing_entry(provider, info, None));
        }
        // model_info rates mark custom pricing, but only the call's own pair registers over the deployment entry
        custom |= deployment.keys().any(|key| key != "litellm_provider");
        update_dictionary(&mut deployment, &pricing.deployment_pricing(&id));
        // _cost_map_entry_prices_anything counts these and any per-token rate as a priced deployment entry
        let other = |name: &str| matches!(name, "input_cost_per_query" | "tiered_pricing");
        let rated = |name: &str| name.contains("cost_per") && name.contains("token");
        let priced = |name: &str| TIMED_RATES.contains(&name) || other(name) || rated(name);
        let mut present = deployment
            .iter()
            .filter(|(_, value)| !matches!(value, Json::Null));
        if custom && present.any(|(name, _)| priced(name.as_str())) {
            fill_missing_rates(&mut deployment);
            registered = deployment;
        }
    }
    (request, registered, custom)
}
// the deployment's own entry bills a missing rate at 0, but a tier table without an output rate keeps the backend's
fn fill_missing_rates(deployment: &mut JsonObject) {
    let open = |row: &Json| !matches!(row, Json::Object(fields) if fields.contains_key("output_cost_per_token"));
    let inherits =
        matches!(deployment.get("tiered_pricing"), Some(Json::List(rows)) if rows.iter().any(open));
    let zero = Json::Number(Number::from(0_u8));
    let input = "input_cost_per_token".to_owned();
    deployment.entry(input).or_insert_with(|| zero.clone());
    if !inherits {
        let output = "output_cost_per_token".to_owned();
        deployment.entry(output).or_insert(zero);
    }
}
// request rates apply only as the set LiteLLM registers; tier rows keep their pricing keys and the rest keeps tool rates
fn applied_rates(request: &JsonObject, registered: &JsonObject) -> (Option<Json>, JsonObject) {
    let has = |key: &str| request.contains_key(key);
    let pair = has("input_cost_per_token") && has("output_cost_per_token");
    let mut applied = registered.clone();
    // register_model merges the call's entry one nested key at a time, so a later size keeps the earlier ones
    if pair || TIMED_RATES.into_iter().any(has) {
        update_dictionary(&mut applied, request);
    }
    let tiers = applied.get("tiered_pricing").map(pricing_tiers);
    applied.retain(|key, _| TOOL_RATES.contains(&key.as_str()));
    if let Some(Json::Object(sizes)) = applied.get_mut(TOOL_RATES[0]) {
        sizes.retain(|key, _| SEARCH_SIZES.contains(&key.as_str()));
    }
    (tiers, applied)
}
pub(super) async fn bill_usage(
    history: Vec<Chunk>,
    call: &MockCall,
    hidden: bool,
    pricing: &dyn PricingRegistration,
) -> Result<Option<records::Usage>, CompletionCallError> {
    let provider = call.call.custom_llm_provider.as_deref().unwrap_or("openai");
    let prompt = if hidden { Some(0) } else { call.prompt_tokens };
    let messages: Vec<_> = from_value(to_value(&call.call.messages)?)?;
    let requested = call.call.non_default_params.get("service_tier");
    let tier: Option<String> = from_value(to_value(requested)?)?;
    let (request, mut registered, custom) = billed_entries(call, provider, pricing);
    let opening = history.first();
    let reported = opening.and_then(|chunk| reported_model(call, chunk, custom));
    if let Some(name) = &reported {
        let bare = name.strip_prefix(&format!("{provider}/")).unwrap_or(name);
        registered = pricing.registered_pricing(&format!("{provider}/{bare}"));
    }
    let (tiers, applied) = applied_rates(&request, &registered);
    let search = get_web_search_options(&call.call.non_default_params);
    let options = search.map_err(CompletionRequestError::from)?;
    let mut jobs = JoinSet::new();
    jobs.spawn_blocking(move || {
        let store = Store::bundled();
        let Some(mut usage) = assemble(&history, (&messages, prompt), &store.load()) else {
            return Ok(history.first().map(|_| calculate_total_usage(&history)));
        };
        if let (None, Some(first)) = (usage.cost, history.first()) {
            let rates = Rates {
                service_tier: tier.as_deref(),
                reported: reported.as_deref(),
                request: from_value(to_value(request)?)?,
                registered: from_value(to_value(registered)?)?,
                tiers: from_value(to_value(tiers)?)?,
            };
            let tools = from_value(to_value(applied)?)?;
            price(&mut usage, first, &store, rates, (&tools, options.as_ref()))?;
        }
        Ok(Some(from_value(to_value(usage)?)?))
    });
    let result = jobs.join_next().await.and_then(Result::ok);
    result.unwrap_or(Ok(None))
}
// cost_calculator bills base_model, else the reported model, at its own cost map entry unless the call prices itself
fn reported_model(call: &MockCall, first: &Chunk, custom: bool) -> Option<String> {
    let response = first.hidden_params.get("provider_response_model");
    let base = call.call.base_model.as_deref();
    let named = base.or_else(|| response?.as_str())?;
    (!custom && named != first.model).then(|| named.to_owned())
}
fn mock_usage(usage: &Usage) -> Option<UsageView> {
    let logged = usage_from_mapping(&transcode(usage).ok()?).ok()?;
    let counts = pricing::pricing_usage(&logged).ok()?;
    let cost = CostUsage::from(&counts);
    let prompt = counts.prompt_tokens_details.unwrap_or_default();
    let field = |key: &str| logged.prompt_tokens_details.as_ref()?.get(key);
    let extras = PromptExtras {
        cache_write_tokens: prompt.cache_write_tokens,
        cache_creation_tokens: prompt.cache_creation_tokens,
        cache_creation_token_details: transcode(&field("cache_creation_token_details")).ok()?,
        cached_tokens_details: transcode(&field("cached_tokens_details")).ok()?,
        character_count: prompt.character_count,
        image_count: prompt.image_count,
        video_length_seconds: prompt.video_length_seconds,
        audio_length_seconds: prompt.audio_length_seconds,
        query_count: prompt.query_count,
    };
    Some(UsageView { cost, extras })
}
type Charge<T = ()> = Result<T, CostError>;
type Pick = fn(&Sizes) -> Option<Decimal>;
pub(super) fn price(
    usage: &mut Usage,
    first: &Chunk,
    store: &Store,
    rates: Rates<'_>,
    tools: (&PriceFields, Option<&Search>),
) -> Charge {
    if let Some(view) = mock_usage(usage) {
        let (mut amount, record) = stream_cost(first, &view, store, rates)?;
        if let Some(Scalar::Text(key)) = record.get("key")
            && let Some(entry) = store.load().catalog.entries.get(key)
        {
            let fees = &entry.prices.provider_specific;
            let geo = usage.inference_geo.as_deref().map(str::to_ascii_lowercase);
            let regional = fees.us.filter(|_| geo.as_deref() == Some("us"));
            let fast = fees.fast.filter(|_| usage.speed.as_deref() == Some("fast"));
            for multiplier in [fast, regional].into_iter().flatten() {
                amount = amount.checked_mul(multiplier).ok_or(CostError::Overflow)?;
            }
            let notes = first.choices.first().map(|row| &row.delta.annotations);
            let cited = matches!(notes, Some(Some(JsonValue::Array(items))) if items.iter().any(|item|
                matches!(item, JsonValue::Object(data) if data.get("type").and_then(JsonValue::as_str) == Some("url_citation"))));
            amount = tool_charges(usage, entry, tools, amount, cited)?;
        }
        usage.cost = (amount > Decimal::ZERO).then_some(amount);
    }
    Ok(())
}
// request tool rates override the catalog's per size, and a provider without its own search calculator bills one search
fn tool_charges(
    usage: &Usage,
    entry: &Entry,
    (tools, options): (&PriceFields, Option<&Search>),
    amount: Decimal,
    cited: bool,
) -> Charge<Decimal> {
    let meta = &entry.fields.metadata;
    let name = meta.litellm_provider.as_str();
    let sizes = search_sizes(
        tools.search_context.as_ref(),
        entry.prices.search_context.as_ref(),
    );
    let details = usage.prompt_tokens_details.as_ref();
    let search = details.and_then(|data| data.web_search_requests);
    let server = Option::as_ref(&usage.server_tool_use).and_then(|op| op.web_search_requests);
    let signal = cited || search.is_some() || server.is_some();
    if name == "groq" && signal {
        let count = |value: i64| u64::try_from(value).ok();
        let calls = usage.server_tool_use.as_ref().map(|tool| ServerToolUse {
            web_search_requests: server.and_then(count),
            browser_open_requests: tool.browser_open_requests.and_then(count),
        });
        let fee =
            web_search_cost(calls.as_ref(), Some(&sizes)).map_err(|_error| CostError::Overflow)?;
        return amount.checked_add(fee).ok_or(CostError::Overflow);
    }
    let maps = name == "gemini" || name.starts_with("vertex_ai");
    let google = maps && !entry.name.to_ascii_lowercase().contains("claude");
    let generic = !maps && !matches!(name, "anthropic" | "perplexity" | "xai");
    let per_query = meta.web_search_billing_unit == Some(Unit::PerQuery);
    let reported = search.filter(|count| google && *count > 0).or(server);
    // xAI counts a usage field the stream usage lacks, and perplexity's token formula bills its prompt searches
    let web = match name {
        "xai" => None,
        "perplexity" => search,
        _ if generic => signal.then_some(1),
        _ => reported,
    };
    let map_queries = details.and_then(|data| data.google_maps_grounding_requests.filter(|_| maps));
    let given_maps = tools.values.other.google_maps_query;
    let maps_rate = given_maps.or(entry.prices.values.other.google_maps_query);
    let search_price = web_price(name, (generic, google), &sizes, options)?;
    let maps_price = maps_rate.unwrap_or_else(|| Decimal::new(if per_query { 14 } else { 25 }, 3));
    let fees = [(web, search_price, google), (map_queries, maps_price, true)];
    add_fees(amount, fees, per_query)
}
// register_model merges a given search table into the catalog's one size at a time
fn search_sizes(given: Option<&Sizes>, catalog: Option<&Sizes>) -> Sizes {
    let size = |pick: Pick| given.and_then(pick).or_else(|| catalog.and_then(pick));
    Sizes {
        search_context_size_low: size(|costs| costs.search_context_size_low),
        search_context_size_medium: size(|costs| costs.search_context_size_medium),
        search_context_size_high: size(|costs| costs.search_context_size_high),
    }
}
// the generic calculator bills the size the call selects, perplexity its low rate, the rest medium
fn web_price(
    name: &str,
    (generic, google): (bool, bool),
    sizes: &Sizes,
    options: Option<&Search>,
) -> Charge<Decimal> {
    let rate = |value: Option<Decimal>| value.map_or(Rate::Absent, Rate::Value);
    if generic {
        let info = ToolModelInfo {
            litellm_provider: None,
            search_context: SearchContextRates {
                low: rate(sizes.search_context_size_low),
                medium: rate(sizes.search_context_size_medium),
                high: rate(sizes.search_context_size_high),
            },
            file_search_per_gb_per_day: Rate::Absent,
            file_search_per_1k_calls: Rate::Absent,
            vector_store_per_gb_per_day: Rate::Absent,
            computer_input_per_1k: Rate::Absent,
            computer_output_per_1k: Rate::Absent,
            code_interpreter_per_session: Rate::Absent,
        };
        return web_search_rate(options, Some(&info)).map_err(|_error| CostError::Overflow);
    }
    if name == "perplexity" {
        return Ok(sizes.search_context_size_low.unwrap_or_default());
    }
    let fallback = Decimal::new(if google { 35 } else { 0 }, 3);
    Ok(sizes.search_context_size_medium.unwrap_or(fallback))
}
// a grounded tool billed per prompt charges at most once
fn add_fees(
    mut amount: Decimal,
    fees: [(Option<i64>, Decimal, bool); 2],
    per_query: bool,
) -> Charge<Decimal> {
    for (count, price, grounded) in fees {
        let limit = if grounded && !per_query { 1 } else { i64::MAX };
        let units = Decimal::from(count.unwrap_or(0).clamp(0, limit));
        let fee = units.checked_mul(price).ok_or(CostError::Overflow)?;
        amount = amount.checked_add(fee).ok_or(CostError::Overflow)?;
    }
    Ok(amount)
}
