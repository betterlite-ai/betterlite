use super::error::CompletionCallError;
use super::request::{BillingLookup, TIER_FIELDS, check_billing_name};
use crate::completion_request::ports::{RetainedPricing as Prices, deployment_id};
use crate::completion_request::{args::JsonObject, call::MockCall, error::CompletionRequestError};
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::cost::context::{IdentityRequest, billing_model_name};
use betterlite_core::cost::{call_price::usage::UsageView, completion::usage::pricing};
use betterlite_core::mock::chat::{Rates, mock_prices, stream_cost};
use betterlite_logging::fields::usage::parse::usage_from_mapping;
use betterlite_models::model_registration::merge::update_dictionary;
use betterlite_models::price_fields::{PriceFields, nested::SearchContextPricing as Sizes};
use betterlite_models::price_lookup::PriceLookup as _;
use betterlite_models::request_pricing::entry::build_custom_pricing_entry;
use betterlite_models::tool_fees::model_info::{Rate, ToolModelInfo};
use betterlite_models::tool_fees::scalar::web_search_rate;
use betterlite_models::tool_signals::kwargs::{WebSearchOptions as Search, get_web_search_options};
use betterlite_models::{billed_tokens::BilledTokenError as CostError, tiered_pricing::Scalar};
use betterlite_models::{catalog::CatalogEntry as Entry, decisions::Json};
use betterlite_models::{cost_usage::CostUsage, metadata::vendor::WebSearchBillingUnit as Unit};
use betterlite_models::{source::CatalogStore as Store, token_cost::prompt_overlap::PromptExtras};
use betterlite_openai::groq_cost::{ServerToolUse, web_search_cost};
use betterlite_streaming::stream_chunk_shaping::records::{JsonValue, StreamChunk as Chunk};
use betterlite_streaming::stream_usage_assembly::wire::Usage;
use rust_decimal::Decimal;
use serde_json::{Number, from_value, to_value};
const TIMED_RATES: [&str; 3] = [
    "input_cost_per_second",
    "output_cost_per_second",
    "cost_per_second",
];
const SEARCH: &str = "search_context_cost_per_query";
const MAPS: &str = "google_maps_grounding_cost_per_query";
type Entries = (JsonObject, JsonObject, bool);
fn billed_entries(call: &MockCall, provider: &str, pricing: &Prices) -> Entries {
    let kwargs = &call.call.kwargs;
    let request = build_custom_pricing_entry(provider, kwargs, None);
    let mut custom = request.len() > 1;
    if let Ok(Some(id)) = deployment_id(kwargs) {
        let mut deployment = JsonObject::new();
        if let Some(Json::Object(info)) = kwargs.get("model_info") {
            deployment = build_custom_pricing_entry(provider, info, None);
            custom |= deployment.len() > 1;
        }
        update_dictionary(&mut deployment, &pricing.registered_pricing(id));
        if custom
            && deployment.keys().any(|key| {
                TIMED_RATES.contains(&key.as_str())
                    || matches!(key.as_str(), "input_cost_per_query" | "tiered_pricing")
                    || (key.contains("cost_per") && key.contains("token"))
            })
        {
            fill_missing_rates(&mut deployment);
            return (request, deployment, true);
        }
    }
    let key = format!("{provider}/{}", call.call.model);
    (request, pricing.registered_pricing(&key), custom)
}
// the deployment's own entry bills a missing rate at 0, but a tier table without an output rate keeps the backend's
fn fill_missing_rates(deployment: &mut JsonObject) {
    let inherits = matches!(deployment.get("tiered_pricing"), Some(Json::List(rows)) if rows.iter().any(|row|
        !matches!(row, Json::Object(fields) if fields.contains_key("output_cost_per_token"))));
    let zero = Json::Number(Number::from(0_u8));
    let input = "input_cost_per_token".to_owned();
    deployment.entry(input).or_insert_with(|| zero.clone());
    if !inherits {
        let output = "output_cost_per_token".to_owned();
        deployment.entry(output).or_insert(zero);
    }
}
fn applied_rates(request: &JsonObject, registered: &JsonObject) -> (Option<Json>, JsonObject) {
    let has = |key: &str| request.contains_key(key);
    let pair = has("input_cost_per_token") && has("output_cost_per_token");
    let mut applied = registered.clone();
    // register_model merges the call's entry one nested key at a time, so a later size keeps the earlier ones
    if pair || TIMED_RATES.into_iter().any(has) {
        update_dictionary(&mut applied, request);
    }
    let mut tiers = applied.shift_remove("tiered_pricing");
    if let Some(Json::List(rows)) = &mut tiers {
        for row in rows {
            if let Json::Object(fields) = row {
                fields.retain(|key, _| TIER_FIELDS.contains(&key.as_str()));
            }
        }
    }
    applied.retain(|key, _| matches!(key.as_str(), SEARCH | MAPS));
    if let Some(Json::Object(sizes)) = applied.get_mut(SEARCH) {
        let keys = [
            "search_context_size_low",
            "search_context_size_medium",
            "search_context_size_high",
        ];
        sizes.retain(|key, _| keys.contains(&key.as_str()));
    }
    (tiers, applied)
}
type Registration = (String, JsonObject);
fn resolve(model: &str, provider: &str, store: &Store, pricing: &Prices) -> Option<Registration> {
    let catalog = mock_prices(Store::from(store.load()));
    let identity = IdentityRequest {
        model: Some(model),
        response: None,
        base_model: None,
        custom_pricing: None,
        custom_llm_provider: Some(provider),
        router_model_id: None,
        region_name: None,
    };
    let lookup = BillingLookup(&catalog, pricing);
    let key = billing_model_name(&identity, &lookup, &catalog)?;
    let entry = pricing.registered_pricing(&key);
    if entry.is_empty() {
        lookup.effective_priced_model(&key, Some(provider))?;
    }
    Some((key, entry))
}
pub(super) fn bill(
    usage: &mut Usage,
    first: &Chunk,
    store: &Store,
    call: &MockCall,
    pricing: &Prices,
) -> Result<(), CompletionCallError> {
    let provider = call.call.custom_llm_provider.as_deref().unwrap_or("openai");
    let response = first.hidden_params.get("provider_response_model");
    let reported = response.and_then(JsonValue::as_str);
    let base = call.call.base_model.as_deref();
    let model = call.call.model.as_str();
    check_billing_name("custom_llm_provider", provider)?;
    check_billing_name("model", model)?;
    check_billing_name("base_model", base.unwrap_or_default())?;
    check_billing_name("provider_response_model", reported.unwrap_or_default())?;
    let (request, fallback, custom) = billed_entries(call, provider, pricing);
    let lookup = |name| resolve(name, provider, store, pricing);
    let requested = fallback.is_empty().then_some(model);
    let (selected, registered) = base
        .or(reported)
        .filter(|_| !custom)
        .and_then(lookup)
        .or_else(|| requested.and_then(lookup))
        .map_or((None, fallback), |(key, entry)| (Some(key), entry));
    let params = &call.call.non_default_params;
    let options = get_web_search_options(params).map_err(CompletionRequestError::from)?;
    let tier: Option<String> = from_value(to_value(params.get("service_tier"))?)?;
    let (tiers, applied) = applied_rates(&request, &registered);
    let rates = Rates {
        service_tier: tier.as_deref(),
        reported: selected.as_deref(),
        request: from_value(to_value(request)?)?,
        registered: from_value(to_value(registered)?)?,
        tiers: from_value(to_value(tiers)?)?,
    };
    let tools = from_value(to_value(applied)?)?;
    price(usage, first, store, rates, (&tools, options.as_ref()))?;
    Ok(())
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
type Fees<'call> = (&'call PriceFields, Option<&'call Search>);
pub(super) fn price(
    usage: &mut Usage,
    first: &Chunk,
    store: &Store,
    rates: Rates<'_>,
    tools: Fees<'_>,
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
    (tools, options): Fees<'_>,
    amount: Decimal,
    cited: bool,
) -> Charge<Decimal> {
    let meta = &entry.fields.metadata;
    let name = meta.litellm_provider.as_str();
    let costs = entry.prices.search_context.as_ref();
    let sizes = search_sizes(tools.search_context.as_ref(), costs);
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
    let counts = (search, server, signal.then_some(1));
    let web = web_fee(name, (generic, google), &sizes, options, counts)?;
    let map_queries = details.and_then(|data| data.google_maps_grounding_requests.filter(|_| maps));
    let given_maps = tools.values.other.google_maps_query;
    let maps_rate = given_maps.or(entry.prices.values.other.google_maps_query);
    let maps_price = maps_rate.unwrap_or_else(|| Decimal::new(if per_query { 14 } else { 25 }, 3));
    add_fees(amount, [web, (map_queries, maps_price, true)], per_query)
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
fn web_fee(
    name: &str,
    (generic, google): (bool, bool),
    sizes: &Sizes,
    options: Option<&Search>,
    (search, server, single): (Option<i64>, Option<i64>, Option<i64>),
) -> Charge<Fee> {
    let rate = |value: Option<Decimal>| value.map_or(Rate::Absent, Rate::Value);
    if generic {
        let mut info = ToolModelInfo::default();
        info.search_context.low = rate(sizes.search_context_size_low);
        info.search_context.medium = rate(sizes.search_context_size_medium);
        info.search_context.high = rate(sizes.search_context_size_high);
        let price = web_search_rate(options, Some(&info)).map_err(|_error| CostError::Overflow)?;
        return Ok((single, price, false));
    }
    if name == "perplexity" {
        let low = sizes.search_context_size_low.unwrap_or_default();
        return Ok((search, low, false));
    }
    let reported = search.filter(|count| google && *count > 0).or(server);
    let count = reported.filter(|_| name != "xai");
    let fallback = Decimal::new(if google { 35 } else { 0 }, 3);
    let medium = sizes.search_context_size_medium.unwrap_or(fallback);
    Ok((count, medium, google))
}
type Fee = (Option<i64>, Decimal, bool);
fn add_fees(mut amount: Decimal, fees: [Fee; 2], per_query: bool) -> Charge<Decimal> {
    for (count, price, grounded) in fees {
        let limit = if grounded && !per_query { 1 } else { i64::MAX };
        let units = Decimal::from(count.unwrap_or(0).clamp(0, limit));
        let fee = units.checked_mul(price).ok_or(CostError::Overflow)?;
        amount = amount.checked_add(fee).ok_or(CostError::Overflow)?;
    }
    Ok(amount)
}
