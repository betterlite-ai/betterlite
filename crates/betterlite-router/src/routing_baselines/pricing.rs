use std::collections::BTreeMap;

use betterlite_models::cost_usage::{CostUsage, PromptDetails};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::merge::update_dictionary;
use betterlite_models::model_registration::{JsonObject, ModelInfoLookup, ModelRegistry};
use betterlite_models::off_peak::schema::OffPeakBlockEntry;
use betterlite_models::price_lookup::{PriceLookup, PriceRecord, PricedModel};
use betterlite_models::tiered_pricing::Tier;
use betterlite_models::token_cost::prompt_overlap::PromptExtras;
use betterlite_models::token_cost::{GenericCostRequest, generic_cost_per_token};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde::de::IgnoredAny;

const CACHE_READ_FIELD: &str = "cache_read_input_token_cost";
const REFERENCE_PROMPT_TOKENS: i64 = 20_000;
const REFERENCE_COMPLETION_TOKENS: i64 = 1_000;
const REFERENCE_CACHED_TOKENS: i64 = 19_000;
const REFERENCE_CREATION_TOKENS: i64 = 1_000;

#[derive(Deserialize)]
struct Tables {
    #[serde(default)]
    tiered_pricing: Option<Vec<Tier>>,
    #[serde(default)]
    off_peak_pricing: Option<BTreeMap<String, IgnoredAny>>,
}

fn object_of(entry: Option<&Json>) -> Option<&JsonObject> {
    match entry {
        Some(Json::Object(fields)) => Some(fields),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            None
        }
    }
}

fn nonempty_text(map: &JsonObject, field: &str) -> Option<&str> {
    match map.get(field) {
        Some(Json::Text(text)) if !text.is_empty() => Some(text),
        _ => None,
    }
}

// Router.get_deployment_model_info: a deployment's own cost-map entry, its base_model defaults, then the built-in entry.
pub async fn deployment_model_info<Lookup>(
    deployment_id: Option<&str>,
    model: &str,
    registry: &mut ModelRegistry,
    lookup: &Lookup,
) -> Option<JsonObject>
where
    Lookup: ModelInfoLookup,
{
    let mut custom = deployment_id
        .and_then(|id| object_of(registry.model_cost.get(id)))
        .cloned();
    let builtin = lookup
        .get_model_info(model, &registry.model_cost, &mut registry.keys)
        .await;
    let mut base_model_key: Option<String> = None;
    if let Some(fields) = &custom {
        if let Some(base_model) = nonempty_text(fields, "base_model") {
            if let Some(base) = lookup
                .get_model_info(base_model, &registry.model_cost, &mut registry.keys)
                .await
            {
                if let Some(Json::Text(key)) = base.get("key") {
                    base_model_key = Some(key.clone());
                }
                let mut merged = base;
                update_dictionary(&mut merged, fields);
                custom = Some(merged);
            }
        }
    }
    let mut merged = match (custom, builtin.clone()) {
        (Some(fields), Some(builtin)) => {
            let mut merged = builtin;
            update_dictionary(&mut merged, &fields);
            merged
        }
        (Some(fields), None) => fields,
        (None, Some(builtin)) => builtin,
        (None, None) => return None,
    };
    let builtin_key = builtin.as_ref().and_then(|info| {
        if let Some(Json::Text(key)) = info.get("key") {
            Some(key.as_str())
        } else {
            None
        }
    });
    let keys: Vec<&str> = [deployment_id.unwrap_or(""), builtin_key.unwrap_or("")]
        .into_iter()
        .chain(base_model_key.as_deref())
        .filter(|key| !key.is_empty())
        .collect();
    if registry.cost_map_omits_token_price(&keys) {
        merged.insert("input_cost_per_token".to_owned(), Json::Null);
        merged.insert("output_cost_per_token".to_owned(), Json::Null);
    }
    Some(merged)
}

// Keeps the tiered and off-peak tables a PriceRecord cannot carry, the way the catalog lookup reads them.
fn priced_model(info: &JsonObject) -> Option<PricedModel> {
    let value = serde_json::to_value(info).ok()?;
    let record: PriceRecord = serde_json::from_value(value.clone()).ok()?;
    let tables: Tables = serde_json::from_value(value).ok()?;
    let off_peak_pricing = info
        .get("off_peak_pricing")
        .and_then(|block| serde_json::from_value::<OffPeakBlockEntry>(block.clone()).ok())
        .and_then(|entry| entry.as_block().cloned());
    let off_peak_cache_read_present = tables
        .off_peak_pricing
        .is_some_and(|block| block.contains_key(CACHE_READ_FIELD));
    Some(PricedModel {
        record,
        tiered_pricing: tables.tiered_pricing.unwrap_or_default(),
        off_peak_pricing,
        off_peak_cache_read_present,
    })
}

// The fixed reference request every baseline candidate is ranked on, never the incoming request.
fn reference_usage() -> CostUsage {
    CostUsage {
        prompt_tokens: REFERENCE_PROMPT_TOKENS,
        completion_tokens: REFERENCE_COMPLETION_TOKENS,
        total_tokens: REFERENCE_PROMPT_TOKENS + REFERENCE_COMPLETION_TOKENS,
        prompt_details: Some(PromptDetails {
            text_tokens: Some(0),
            audio_tokens: None,
            image_tokens: None,
            video_tokens: None,
            web_search_requests: None,
        }),
        completion_details: None,
        cache_read_tokens: Some(REFERENCE_CACHED_TOKENS),
        numeric_extras: BTreeMap::new(),
    }
}

fn reference_extras() -> PromptExtras {
    PromptExtras {
        cache_write_tokens: None,
        cache_creation_tokens: Some(REFERENCE_CREATION_TOKENS),
        cache_creation_token_details: None,
        cached_tokens_details: None,
        character_count: None,
        image_count: None,
        video_length_seconds: None,
        audio_length_seconds: None,
        query_count: None,
    }
}

// _priced: the reference request costed through the shared engine, or None when it prices to nothing.
pub fn reference_cost(
    info: &JsonObject,
    model: &str,
    provider: &str,
    lookup: &dyn PriceLookup,
    database: &jiff::tz::TimeZoneDatabase,
    moment: DateTime<Utc>,
) -> Option<Decimal> {
    let priced = priced_model(info)?;
    let usage = reference_usage();
    let extras = reference_extras();
    let request = GenericCostRequest {
        model,
        custom_llm_provider: Some(provider),
        usage: &usage,
        prompt_extras: &extras,
        supplied_pricing: Some(&priced),
        service_tier: None,
        data_residency: None,
        vertex_location: None,
        moment,
    };
    let costs = generic_cost_per_token(&request, lookup, database).ok()?;
    let cost = costs.prompt_cost.checked_add(costs.completion_cost)?;
    (cost > Decimal::ZERO).then_some(cost)
}
