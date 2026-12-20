use std::collections::BTreeMap;

use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_registration::{ModelCostEntries, ModelRegistry};
use betterlite_models::provider_model_sets::ProviderModelSets;
use betterlite_models::resolution::ResolutionContext;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::routing_baselines::baseline::{
    Baseline, BaselineResolver, hardest_tier_models,
};
use betterlite_router::tier_definitions::model::{TierModelEntry, TierPool, TierSet};
use chrono::{DateTime, Utc};
use indexmap::IndexMap;

use super::fake::{Catalog, cost_map};
use super::wire::{BaselineView, Input};

const REFERENCE_SECONDS: i64 = 1_700_000_000;

fn tier_set(tiers: &BTreeMap<String, Vec<String>>) -> TierSet {
    let pools = tiers
        .iter()
        .map(|(name, models)| {
            let entries = models
                .iter()
                .map(|model| TierModelEntry {
                    model_name: model.clone(),
                    params: IndexMap::new(),
                })
                .collect();
            (name.clone(), TierPool::Pool(entries))
        })
        .collect();
    TierSet {
        definitions: None,
        pools,
        labels: BTreeMap::new(),
        non_reasoning: false,
        fallback: None,
    }
}

pub(super) async fn resolve_baseline(
    input: &Input,
    deployments: &[DeploymentSpec],
    resolution: &ResolutionContext<'_>,
) -> Result<Option<BaselineView>, String> {
    if input.tiers.is_empty() {
        return Ok(None);
    }
    let groups = hardest_tier_models(&tier_set(&input.tiers));
    let names: Vec<&str> = groups.iter().map(String::as_str).collect();
    let mut registry = ModelRegistry {
        model_cost: cost_map(&input.catalog),
        runtime_registered: ModelCostEntries::new(),
        provider_sets: ProviderModelSets::default(),
        keys: ModelCostKeys::default(),
        live_replay: None,
    };
    let catalog = Catalog {
        entries: input.catalog.clone(),
    };
    let database = jiff::tz::TimeZoneDatabase::none();
    let moment: DateTime<Utc> = DateTime::from_timestamp(REFERENCE_SECONDS, 0_u32)
        .ok_or_else(|| "the reference moment is outside the calendar".to_owned())?;
    let mut resolver = BaselineResolver {
        deployments,
        registry: &mut registry,
        lookup: &catalog,
        prices: &catalog,
        database: &database,
    };
    let baseline: Option<Baseline> = resolver.resolve(&names, resolution, moment).await;
    Ok(baseline.map(|chosen| BaselineView {
        model: chosen.model,
        deployment_id: chosen.deployment_id,
    }))
}
