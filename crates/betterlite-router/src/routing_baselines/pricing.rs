use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;

use betterlite_models::cost_usage::{CostUsage, PromptDetails};
use betterlite_models::decisions::Json;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_registration::{JsonObject, ModelInfoLookup, ModelRegistry};
use betterlite_models::off_peak::schema::{OffPeakBlock, OffPeakBlockEntry};
use betterlite_models::price_lookup::{PriceLookup, PriceRecord, PricedModel};
use betterlite_models::resolution::ResolutionContext;
use betterlite_models::tiered_pricing::Tier;
use betterlite_models::token_cost::prompt_overlap::PromptExtras;
use betterlite_models::token_cost::{GenericCostRequest, generic_cost_per_token};
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;

use crate::catalog_updates::catalog::DeploymentCatalog;
use crate::deployment_model_info::cache::DiscoveryCache;
use crate::deployment_model_info::deployment_info::get_deployment_model_info;
use crate::deployment_model_info::discovery::CatalogSnapshot;
use crate::deployment_model_info::metadata::{ModelMetadataSource, RouterMetadata};

const CACHE_READ_FIELD: &str = "cache_read_input_token_cost";
const REFERENCE_PROMPT_TOKENS: i64 = 20_000;
const REFERENCE_COMPLETION_TOKENS: i64 = 1_000;
const REFERENCE_CACHED_TOKENS: i64 = 19_000;
const REFERENCE_CREATION_TOKENS: i64 = 1_000;

struct LookupSource<'lookup, Lookup>(&'lookup Lookup, &'lookup JsonObject);

impl<Lookup> ModelMetadataSource for LookupSource<'_, Lookup>
where
    Lookup: ModelInfoLookup,
{
    type Error = Infallible;

    async fn get_model_info(
        &self,
        model: &str,
        keys: &mut ModelCostKeys,
    ) -> Result<Option<JsonObject>, Infallible> {
        if model.is_empty() {
            return Ok(None);
        }
        Ok(self.0.get_model_info(model, self.1, keys).await)
    }
}

// Router.get_deployment_model_info: a deployment's own cost-map entry, its base_model defaults, then the built-in entry.
pub async fn deployment_model_info<Lookup>(
    deployment_id: Option<&str>,
    model: &str,
    registry: &mut ModelRegistry,
    lookup: &Lookup,
    resolution: &ResolutionContext<'_>,
) -> Option<JsonObject>
where
    Lookup: ModelInfoLookup,
{
    let mut keys = ModelCostKeys {
        lowercase_index: registry.keys.lowercase_index.clone(),
        generation: registry.keys.generation,
    };
    let info = {
        let catalog = Arc::new(DeploymentCatalog::default());
        let snapshot = CatalogSnapshot { catalog: &catalog };
        let discovery = DiscoveryCache::for_deployments(1);
        let source = LookupSource(lookup, &registry.model_cost);
        let metadata = RouterMetadata {
            snapshot: &snapshot,
            discovery: &discovery,
            registry,
            resolution,
            source: &source,
        };
        get_deployment_model_info(&metadata, deployment_id.unwrap_or(""), model, &mut keys).await
    };
    registry.keys = keys;
    info
}

fn parse_tiered(value: &Json) -> Vec<Tier> {
    serde_json::to_string(value)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn parse_off_peak(value: &Json) -> (Option<OffPeakBlock>, bool) {
    let block = serde_json::to_string(value)
        .ok()
        .and_then(|text| serde_json::from_str::<OffPeakBlockEntry>(&text).ok())
        .and_then(|entry| entry.as_block().cloned());
    let present = matches!(value, Json::Object(fields) if fields.contains_key(CACHE_READ_FIELD));
    (block, present)
}

// Decodes the tables a PriceRecord cannot carry; the core builder is pub(super) in betterlite-core.
#[must_use]
pub fn priced_model(info: &JsonObject, public: Option<&PricedModel>) -> Option<PricedModel> {
    let mut record: PriceRecord = serde_json::from_value(serde_json::to_value(info).ok()?).ok()?;
    if let Some(overrides) = public {
        for (key, value) in &overrides.record {
            record.entry(key.clone()).or_insert_with(|| value.clone());
        }
    }
    let tiered_pricing = info.get("tiered_pricing").map_or_else(
        || public.map_or_else(Vec::new, |priced| priced.tiered_pricing.clone()),
        parse_tiered,
    );
    let (off_peak_pricing, cache_read_present) = info.get("off_peak_pricing").map_or_else(
        || {
            public.map_or((None, false), |priced| {
                (
                    priced.off_peak_pricing.clone(),
                    priced.off_peak_cache_read_present,
                )
            })
        },
        parse_off_peak,
    );
    Some(PricedModel {
        record,
        tiered_pricing,
        off_peak_pricing,
        off_peak_cache_read_present: cache_read_present,
    })
}

// The fixed reference request every baseline candidate is ranked on, never the incoming request.
const fn reference_request() -> (CostUsage, PromptExtras) {
    let usage = CostUsage {
        prompt_tokens: REFERENCE_PROMPT_TOKENS,
        completion_tokens: REFERENCE_COMPLETION_TOKENS,
        total_tokens: 21_000,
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
    };
    let extras = PromptExtras {
        cache_write_tokens: None,
        cache_creation_tokens: Some(REFERENCE_CREATION_TOKENS),
        cache_creation_token_details: None,
        cached_tokens_details: None,
        character_count: None,
        image_count: None,
        video_length_seconds: None,
        audio_length_seconds: None,
        query_count: None,
    };
    (usage, extras)
}

// _priced: the reference request costed through the shared engine, or None when it prices to nothing.
#[must_use]
pub fn reference_cost(
    info: &JsonObject,
    qualified: &str,
    lookup: &dyn PriceLookup,
    database: &TimeZoneDatabase,
    moment: DateTime<Utc>,
) -> Option<Decimal> {
    let (provider, model) = qualified.split_once('/')?;
    let priced = priced_model(info, None)?;
    let (usage, extras) = reference_request();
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
    let breakdown = generic_cost_per_token(&request, lookup, database).ok()?;
    let total = breakdown
        .prompt_cost
        .checked_add(breakdown.completion_cost)?;
    (total > Decimal::ZERO).then_some(total)
}
