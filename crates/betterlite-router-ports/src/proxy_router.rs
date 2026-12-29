use std::collections::BTreeSet;
use std::mem;
use std::sync::{LockResult, Mutex, MutexGuard, PoisonError};

use betterlite_models::decisions::Json;
use betterlite_models::lookup::cost_map_keys::backend_cost_map_keys;
use betterlite_models::model_registration::{JsonObject, ModelRegistry};
use betterlite_models::provider_model_sets::ProviderModelSets;
use betterlite_router::deployment_pricing::deployment::Deployment;
use scopeguard::{ScopeGuard, guard};

use self::follow::validate_history;
use self::parameters::remember_catalog;
use self::router::ProxyRouter;

pub mod construction;
pub mod deployment_info;
pub mod error;
pub mod indexes;
pub mod model_info;
pub mod parameters;
pub mod parts;
pub mod pre_call_inputs;
pub mod router;

mod build;
mod follow;

pub struct RouterRegistry {
    held: Mutex<ModelRegistry>,
    history: Mutex<ProviderModelSets>,
}

type Held<'a> = MutexGuard<'a, ModelRegistry>;
pub type RegistrationGuard<'a> = ScopeGuard<Held<'a>, Box<dyn FnOnce(Held<'a>) + 'a>>;

impl From<ModelRegistry> for RouterRegistry {
    fn from(mut registry: ModelRegistry) -> Self {
        if validate_history(&registry.provider_sets).is_err() {
            registry.provider_sets = ProviderModelSets::default();
        }
        Self {
            history: Mutex::new(registry.provider_sets.clone()),
            held: Mutex::new(registry),
        }
    }
}

impl RouterRegistry {
    pub fn lock(&self) -> LockResult<RegistrationGuard<'_>> {
        let finish = |mut registry: Held<'_>| {
            let mut history = self.history.lock().unwrap_or_else(PoisonError::into_inner);
            if validate_history(&registry.provider_sets).is_err() {
                registry.provider_sets = mem::take(&mut *history);
            }
            history.sets.clone_from(&registry.provider_sets.sets);
        };
        match self.held.lock() {
            Ok(held) => Ok(guard(held, Box::new(finish))),
            Err(error) => Err(PoisonError::new(guard(
                error.into_inner(),
                Box::new(finish),
            ))),
        }
    }
}

fn live_keys(router: &ProxyRouter, registry: &ModelRegistry) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    let mut register = |key: &str, info: &JsonObject| {
        let openrouter =
            matches!(info.get("litellm_provider"), Some(Json::Text(name)) if name == "openrouter");
        let name = match key.split_once('/') {
            Some((_, rest)) if openrouter => rest,
            _ => key,
        };
        keys.insert(name.to_owned());
    };
    for (key, info) in &registry.runtime_registered {
        register(key, info);
    }
    for spec in &router.catalog_snapshot().models {
        if let Ok(deployment) = Deployment::read(&spec.litellm_params, &spec.model_info) {
            let target = deployment.target;
            if let Some(id) = target.model_id {
                register(id, deployment.model_info);
            }
            for key in backend_cost_map_keys(target.model, target.custom_llm_provider) {
                register(&key, deployment.model_info);
            }
        }
    }
    keys
}

fn active_memberships(router: &ProxyRouter, registry: &ModelRegistry) -> Option<ProviderModelSets> {
    let Err(error) = validate_history(&registry.provider_sets) else {
        return None;
    };
    tracing::warn!(%error, "pruning inactive provider memberships after registration");
    let keys = live_keys(router, registry);
    let mut history = router
        .registry
        .history
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let mut retained = ProviderModelSets::default();
    // Sync publishes after refreshing prices. The edit's new memberships already have register_model normalization.
    for (provider, names) in &registry.provider_sets.sets {
        let old = history.sets.get(provider);
        let active = names
            .iter()
            .filter(|name| keys.contains(*name) || old.is_none_or(|prior| !prior.contains(*name)));
        retained
            .sets
            .entry(*provider)
            .or_default()
            .extend(active.cloned());
    }
    remember_catalog(&mut retained, &router.lookup.model_cost.load().catalog);
    // Current rows can stand alone even when no historical window fits beside them.
    *history = if validate_history(&retained).is_ok() {
        retained.clone()
    } else {
        ProviderModelSets::default()
    };
    Some(retained)
}

mod tests;
