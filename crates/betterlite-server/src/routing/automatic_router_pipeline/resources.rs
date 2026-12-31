use std::ptr::addr_eq;
use std::sync::{Arc, PoisonError, Weak};

use betterlite_config::sections::complexity_turn_overrides::KeywordMatching;
use betterlite_error::error::ErrorClass;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_registration::{
    JsonObject, ModelCostEntries, ModelInfoLookup, ModelRegistry,
};
use betterlite_models::provider_model_sets::ProviderModelSets;
use betterlite_router::complexity_scoring::decision::SavingsBaseline;
use betterlite_router::complexity_turn_overrides::semantic::SemanticKeywordIndex;
use betterlite_router::routing_baselines::baseline::{
    Baseline, BaselineResolver, hardest_tier_models,
};
use betterlite_router::strategy_registration::complexity::ComplexityStrategy;
use betterlite_router_ports::proxy_router::model_info::tables::live_registration_info;
use tokio::sync::OnceCell;

use super::{Attempt, LiveStrategies, RouterRouteEmbedder, internal};

// A catalog edit preserves untouched strategy Arcs. A replacement gets new prices and a new keyword index.
#[derive(Default)]
pub(in crate::routing) struct Slots(Vec<(Weak<ComplexityStrategy>, Arc<Resources>)>);

pub(super) struct Resources {
    savings: OnceCell<Option<Baseline>>,
    pub(super) keywords: Option<SemanticKeywordIndex<RouterRouteEmbedder>>,
}

impl ModelInfoLookup for Attempt<'_> {
    async fn get_model_info(
        &self,
        model: &str,
        model_cost: &JsonObject,
        keys: &mut ModelCostKeys,
    ) -> Option<JsonObject> {
        live_registration_info(self.service.router, model, model_cost, keys).await
    }

    fn clear_caches(&self) {
        self.service.router.live_snapshot().clear_caches();
    }
}

pub(super) fn registered(
    attempt: &Attempt<'_>,
    strategy: &ComplexityStrategy,
) -> Result<Arc<Resources>, ErrorClass> {
    let registry = &attempt.snapshot.strategies.complexity;
    let entry = registry
        .entries
        .get(&strategy.model_name)
        .and_then(|rows| {
            rows.iter()
                .find(|row| addr_eq(row.strategy.as_ref(), strategy))
        })
        .ok_or_else(|| internal("missing registered complexity router"))?;
    Ok(slot(attempt.live, &entry.strategy))
}

pub(super) fn slot(live: &LiveStrategies, strategy: &Arc<ComplexityStrategy>) -> Arc<Resources> {
    let owner = Arc::downgrade(strategy);
    let mut slots = live
        .resources
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    slots.0.retain(|(instance, _)| instance.strong_count() > 0);
    if let Some((_, existing)) = slots.0.iter().find(|(instance, _)| instance.ptr_eq(&owner)) {
        return Arc::clone(existing);
    }
    let entry = Arc::new(Resources {
        savings: OnceCell::new(),
        keywords: keywords(live, strategy),
    });
    slots.0.push((owner, Arc::clone(&entry)));
    entry
}

fn keywords(
    live: &LiveStrategies,
    strategy: &ComplexityStrategy,
) -> Option<SemanticKeywordIndex<RouterRouteEmbedder>> {
    if strategy.turns.keyword_matching != KeywordMatching::Semantic {
        return None;
    }
    SemanticKeywordIndex::new(
        &strategy.turns,
        &strategy.resolved.tiers,
        Arc::clone(&live.registration.ports.embedder),
    )
    .inspect_err(|error| tracing::warn!(%error, "semantic keywords unavailable"))
    .ok()
}

impl Resources {
    pub(super) async fn baseline(
        &self,
        attempt: &Attempt<'_>,
        strategy: &ComplexityStrategy,
    ) -> Option<SavingsBaseline<'_>> {
        let saved = self.savings.get_or_init(|| price(attempt, strategy)).await;
        saved.as_ref().map(|value| SavingsBaseline {
            model: &value.model,
            deployment_id: value.deployment_id.as_deref(),
        })
    }
}

async fn price(attempt: &Attempt<'_>, strategy: &ComplexityStrategy) -> Option<Baseline> {
    let groups = hardest_tier_models(&strategy.resolved.tiers);
    let names: Vec<&str> = groups.iter().map(String::as_str).collect();
    let service = attempt.service;
    let cost = service.state.cost_service.service.as_ref().ok()?;
    let snapshot = cost.lookup.model_cost.load();
    let resolution = cost.lookup.resolution(&snapshot);
    let model_cost = service
        .router
        .registry
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .model_cost
        .clone();
    let mut registry = ModelRegistry {
        model_cost,
        runtime_registered: ModelCostEntries::new(),
        provider_sets: ProviderModelSets::default(),
        keys: ModelCostKeys::default(),
        live_replay: None,
    };
    let mut resolver = BaselineResolver {
        deployments: &attempt.snapshot.catalog.models,
        registry: &mut registry,
        lookup: attempt,
        prices: &cost.lookup,
        database: &cost.database,
    };
    let now = service.state.virtual_key_auth.clock.now();
    resolver.resolve(&names, &resolution, now).await
}
