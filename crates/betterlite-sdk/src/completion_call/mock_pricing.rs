use betterlite_core::cost::{call_price::usage::UsageView, completion::usage::pricing};
use betterlite_core::mock::chat::{Rates, stream_cost};
use betterlite_logging::fields::usage::parse::usage_from_mapping;
use betterlite_models::catalog::CatalogEntry;
use betterlite_models::{billed_tokens::BilledTokenError as CostError, tiered_pricing::Scalar};
use betterlite_models::{cost_usage::CostUsage, metadata::vendor::WebSearchBillingUnit as Unit};
use betterlite_models::{source::CatalogStore as Store, token_cost::prompt_overlap::PromptExtras};
use betterlite_openai::groq_cost::{ServerToolUse, web_search_cost};
use betterlite_streaming::stream_chunk_shaping::records::StreamChunk as Chunk;
use betterlite_streaming::stream_usage_assembly::wire::Usage;
use rust_decimal::Decimal;
fn mock_usage(usage: &Usage) -> Option<UsageView> {
    let fields = serde_json::from_value(serde_json::to_value(usage).ok()?).ok()?;
    let counts = pricing::pricing_usage(&usage_from_mapping(&fields).ok()?).ok()?;
    let cost = CostUsage::from(&counts);
    let prompt = counts.prompt_tokens_details.unwrap_or_default();
    let details = usage.prompt_tokens_details.as_ref();
    let writes = details.and_then(|detail| detail.cache_creation_token_details.as_ref());
    let hits = details.and_then(|data| data.extra.get("cached_tokens_details"));
    let extras = PromptExtras {
        cache_write_tokens: prompt.cache_write_tokens,
        cache_creation_tokens: prompt.cache_creation_tokens,
        cache_creation_token_details: serde_json::from_value(serde_json::to_value(writes).ok()?)
            .ok()?,
        cached_tokens_details: serde_json::from_value(serde_json::to_value(hits).ok()?).ok()?,
        character_count: prompt.character_count,
        image_count: prompt.image_count,
        video_length_seconds: prompt.video_length_seconds,
        audio_length_seconds: prompt.audio_length_seconds,
        query_count: prompt.query_count,
    };
    Some(UsageView { cost, extras })
}
type Charge<T = ()> = Result<T, CostError>;
pub(super) fn price(usage: &mut Usage, first: &Chunk, store: &Store, rates: Rates<'_>) -> Charge {
    if let Some(view) = mock_usage(usage) {
        let (mut amount, record) = stream_cost(first, &view, store, rates)?;
        if let Some(Scalar::Text(key)) = record.get("key")
            && let Some(entry) = store.load().catalog.entries.get(key)
        {
            let terms = &entry.prices.provider_specific;
            let geo = usage.inference_geo.as_deref().map(str::to_ascii_lowercase);
            let regional = terms.us.filter(|_| geo.as_deref() == Some("us"));
            let speed = usage.speed.as_deref();
            let fast = terms.fast.filter(|_| speed == Some("fast"));
            for multiplier in [fast, regional].into_iter().flatten() {
                amount = amount.checked_mul(multiplier).ok_or(CostError::Overflow)?;
            }
            amount = tool_charges(usage, entry, amount)?;
        }
        usage.cost = (amount > Decimal::ZERO).then_some(amount);
    }
    Ok(())
}
fn tool_charges(usage: &Usage, entry: &CatalogEntry, mut amount: Decimal) -> Charge<Decimal> {
    let meta = &entry.fields.metadata;
    let name = meta.litellm_provider.as_str();
    let costs = entry.prices.search_context.as_ref();
    if name == "groq" {
        let count = |value: i64| u64::try_from(value).ok();
        let calls = usage.server_tool_use.as_ref().map(|tool| ServerToolUse {
            web_search_requests: tool.web_search_requests.and_then(count),
            browser_open_requests: tool.browser_open_requests.and_then(count),
        });
        let fee = web_search_cost(calls.as_ref(), costs).map_err(|_error| CostError::Overflow)?;
        return amount.checked_add(fee).ok_or(CostError::Overflow);
    }
    let maps = name == "gemini" || name.starts_with("vertex_ai");
    let google = maps && !entry.name.to_ascii_lowercase().contains("claude");
    let per_query = meta.web_search_billing_unit == Some(Unit::PerQuery);
    let details = usage.prompt_tokens_details.as_ref().filter(|_| maps);
    let search = details.and_then(|data| data.web_search_requests);
    let tool = Option::as_ref(&usage.server_tool_use).and_then(|op| op.web_search_requests);
    let web = search.filter(|count| google && *count > 0).or(tool);
    let map_queries = details.and_then(|data| data.google_maps_grounding_requests);
    let rate = costs.and_then(|cost| cost.search_context_size_medium);
    let maps_rate = entry.prices.values.other.google_maps_query;
    let web_price = rate.unwrap_or_else(|| Decimal::new(if google { 35 } else { 0 }, 3));
    let maps_price = maps_rate.unwrap_or_else(|| Decimal::new(if per_query { 14 } else { 25 }, 3));
    for (count, price, grounded) in [(web, web_price, google), (map_queries, maps_price, true)] {
        let limit = if grounded && !per_query { 1 } else { i64::MAX };
        let units = Decimal::from(count.unwrap_or(0).clamp(0, limit));
        let fee = units.checked_mul(price).ok_or(CostError::Overflow)?;
        amount = amount.checked_add(fee).ok_or(CostError::Overflow)?;
    }
    Ok(amount)
}
