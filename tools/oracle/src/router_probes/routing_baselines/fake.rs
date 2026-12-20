use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_anthropic::cache_aware_routing::services::MinimumCacheTokens;
use betterlite_anthropic::cache_prediction_targets::plan_counting::ThinkingCacheSupport;
use betterlite_models::decisions::Json;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_registration::{
    JsonObject, ModelCostEntries, ModelInfoLookup, ModelRegistry,
};
use betterlite_models::price_lookup::{PriceLookup, PriceRecord, PricedModel};
use betterlite_models::provider_model_sets::ProviderModelSets;
use betterlite_models::resolution::ResolutionContext;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::routing_baselines::collector::{BaselineRouter, Clock, TokenCounter};
use betterlite_router::routing_baselines::pricing::deployment_model_info;
use secrecy::SecretString;

const DEFAULT_MINIMUM: i64 = 1024;
// one triple per counted request: the full body first, then the two prefixes, which must not exceed it
const COUNT_RESULTS: [i64; 6] = [5_000, 3_000, 3_000, 7_000, 6_000, 6_000];
const COUNT_FALLBACK: i64 = 9_000;

pub(super) fn model_registry(model_cost: &BTreeMap<String, JsonObject>) -> ModelRegistry {
    ModelRegistry {
        model_cost: model_cost
            .iter()
            .map(|(name, entry)| (name.clone(), Json::Object(entry.clone())))
            .collect(),
        runtime_registered: ModelCostEntries::new(),
        provider_sets: ProviderModelSets::default(),
        keys: ModelCostKeys::default(),
        live_replay: None,
    }
}

fn bare(model: &str) -> &str {
    model
        .split_once('/')
        .map_or(model, |(_provider, rest)| rest)
}

#[derive(Clone)]
pub(super) struct ProbeClock(pub(super) Arc<Mutex<f64>>);

impl ProbeClock {
    pub(super) fn set(&self, now: f64) {
        let mut slot = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        *slot = now;
        drop(slot);
    }
}

impl Clock for ProbeClock {
    fn now(&self) -> f64 {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub(super) struct ProbeCounter(pub(super) AtomicUsize);

impl TokenCounter for ProbeCounter {
    fn count(
        &self,
        _model: &str,
        _api_key: &SecretString,
        _body: &Json,
        _api_base: &str,
    ) -> impl Future<Output = Option<i64>> + Send {
        let index = self.0.fetch_add(1, Ordering::Relaxed);
        ready(Some(
            COUNT_RESULTS.get(index).copied().unwrap_or(COUNT_FALLBACK),
        ))
    }
}

pub(super) struct Thinking;

impl ThinkingCacheSupport for Thinking {
    fn preserves_thinking_cache(&self, _model: &str) -> impl Future<Output = bool> + Send {
        ready(true)
    }
}

pub(super) struct Minimum<'input>(pub(super) &'input BTreeMap<String, JsonObject>);

impl MinimumCacheTokens for Minimum<'_> {
    fn minimum_tokens(&self, model: &str) -> i64 {
        let Some(Json::Number(tokens)) = self
            .0
            .get(bare(model))
            .and_then(|entry| entry.get("prompt_cache_min_tokens"))
        else {
            return DEFAULT_MINIMUM;
        };
        tokens.as_i64().unwrap_or(DEFAULT_MINIMUM)
    }
}

// The case's catalog answers both lookups: the model-info one the cost engine reads and the priced one the rates come from.
pub(super) struct Catalog {
    pub(super) entries: BTreeMap<String, JsonObject>,
}

impl ModelInfoLookup for Catalog {
    fn get_model_info(
        &self,
        model: &str,
        model_cost: &JsonObject,
        _keys: &mut ModelCostKeys,
    ) -> impl Future<Output = Option<JsonObject>> + Send {
        let found = [model, bare(model)].into_iter().find_map(|key| {
            let Some(Json::Object(entry)) = model_cost.get(key) else {
                return None;
            };
            let mut info = entry.clone();
            info.insert("key".to_owned(), Json::Text(key.to_owned()));
            Some(info)
        });
        ready(found)
    }

    fn clear_caches(&self) {}
}

impl PriceLookup for Catalog {
    fn effective_model_info(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Option<PriceRecord> {
        let qualified =
            custom_llm_provider.map_or_else(|| model.to_owned(), |name| format!("{name}/{model}"));
        let entry = self
            .entries
            .get(&qualified)
            .or_else(|| self.entries.get(model))?;
        serde_json::from_value(serde_json::to_value(entry).ok()?).ok()
    }

    fn raw_cost_map_entry(&self, key: &str) -> Option<PriceRecord> {
        let entry = self.entries.get(key)?;
        serde_json::from_value(serde_json::to_value(entry).ok()?).ok()
    }

    fn effective_priced_model(&self, _model: &str, _provider: Option<&str>) -> Option<PricedModel> {
        None
    }
}

pub(super) struct ProbeRouter<'input, 'resolution, 'context> {
    pub(super) deployments: &'input [DeploymentSpec],
    pub(super) entries: &'input BTreeMap<String, JsonObject>,
    pub(super) resolution: &'resolution ResolutionContext<'context>,
}

impl BaselineRouter for ProbeRouter<'_, '_, '_> {
    fn deployment(&self, deployment_id: &str) -> Option<DeploymentSpec> {
        self.deployments
            .iter()
            .find(|spec| spec.id() == Some(deployment_id))
            .cloned()
    }

    fn prices(
        &self,
        deployment_id: Option<&str>,
        model: &str,
    ) -> impl Future<Output = Option<JsonObject>> + Send {
        let requested = deployment_id.map(str::to_owned);
        let name = model.to_owned();
        let resolution = self.resolution;
        let catalog = Catalog {
            entries: self.entries.clone(),
        };
        let mut registry = model_registry(self.entries);
        async move {
            deployment_model_info(
                requested.as_deref(),
                &name,
                &mut registry,
                &catalog,
                resolution,
            )
            .await
        }
    }
}
