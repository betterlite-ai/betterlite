use std::collections::BTreeSet;
use std::sync::{LockResult, Mutex, MutexGuard, PoisonError};

use betterlite_models::decisions::Json;
use betterlite_models::lookup::cost_map_keys::backend_cost_map_keys;
use betterlite_models::model_registration::{JsonObject, ModelRegistry};
use betterlite_models::provider_model_sets::ProviderModelSets;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_pricing::deployment::Deployment;
use scopeguard::{ScopeGuard, guard};

use self::follow::within_history_limit;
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

fn live_keys(catalog: &DeploymentCatalog, registry: &ModelRegistry) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    let mut register = |key: &str, info: &JsonObject| {
        keys.insert(key.to_owned());
        if let Some((prefix, name)) = key.split_once('/') {
            let openrouter = matches!(info.get("litellm_provider"), Some(Json::Text(provider)) if provider == "openrouter");
            if openrouter || matches!(prefix, "cohere" | "azure") {
                keys.insert(name.to_owned());
            }
            if prefix == "azure" {
                keys.insert(format!("mistral/{name}"));
            }
        }
    };
    for (key, info) in &registry.runtime_registered {
        register(key, info);
    }
    for spec in &catalog.models {
        if let Ok(deployment) = Deployment::read(&spec.litellm_params, &spec.model_info) {
            let target = deployment.target;
            // An off-peak override can inherit its provider from the backend.
            let info = match target.model_id.and_then(|id| registry.model_cost.get(id)) {
                Some(Json::Object(row)) => row,
                _ => deployment.model_info,
            };
            if let Some(id) = target.model_id {
                register(id, info);
            }
            register(target.model, info);
            for key in backend_cost_map_keys(target.model, target.custom_llm_provider) {
                register(&key, info);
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
    if !within_history_limit(&retained) {
        tracing::warn!("pruning inactive provider memberships after registration");
        let keys = live_keys(&router.catalog_snapshot(), registry);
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
