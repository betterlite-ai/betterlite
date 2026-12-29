use std::collections::BTreeSet;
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

pub struct RouterRegistry(Mutex<ModelRegistry>);

type Held<'a> = MutexGuard<'a, ModelRegistry>;
pub type RegistrationGuard<'a> = ScopeGuard<Held<'a>, fn(Held<'_>)>;

impl RouterRegistry {
    // The edit collects all registrations, including names already in the published membership index.
    pub fn lock(&self) -> LockResult<RegistrationGuard<'_>> {
        let finish: fn(Held<'_>) =
            |mut registry| registry.provider_sets = ProviderModelSets::default();
        match self.0.lock() {
            Ok(held) => Ok(guard(held, finish)),
            Err(error) => Err(PoisonError::new(guard(error.into_inner(), finish))),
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

fn active_memberships(router: &ProxyRouter, registry: &ModelRegistry) -> ProviderModelSets {
    let mut retained = router.costs().memberships.clone();
    for (provider, names) in &registry.provider_sets.sets {
        retained
            .sets
            .entry(*provider)
            .or_default()
            .extend(names.iter().cloned());
    }
    if let Err(error) = validate_history(&retained) {
        tracing::warn!(%error, "pruning inactive provider memberships after registration");
        let keys = live_keys(router, registry);
        for (provider, names) in &mut retained.sets {
            let pending = registry.provider_sets.sets.get(provider);
            names.retain(|name| {
                keys.contains(name) || pending.is_some_and(|new| new.contains(name))
            });
        }
        remember_catalog(&mut retained, &router.lookup.model_cost.load().catalog);
    }
    retained
}

mod tests;
