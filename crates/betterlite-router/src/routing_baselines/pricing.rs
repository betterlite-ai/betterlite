use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;

use betterlite_models::cost_usage::{CostUsage, PromptDetails};
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_registration::{JsonObject, ModelInfoLookup, ModelRegistry};
use betterlite_models::off_peak::schema::OffPeakBlockEntry;
use betterlite_models::price_lookup::{PriceLookup, PriceRecord, PricedModel};
use betterlite_models::resolution::ResolutionContext;
use betterlite_models::tiered_pricing::Tier;
use betterlite_models::token_cost::prompt_overlap::PromptExtras;
use betterlite_models::token_cost::{GenericCostRequest, generic_cost_per_token};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde::de::IgnoredAny;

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

#[derive(Deserialize)]
struct Tables {
    #[serde(default)]
    tiered_pricing: Option<Vec<Tier>>,
    #[serde(default)]
    off_peak_pricing: Option<BTreeMap<String, IgnoredAny>>,
}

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
    // The fixed reference request every baseline candidate is ranked on, never the incoming request.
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
