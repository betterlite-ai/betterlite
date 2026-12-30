use std::collections::{BTreeMap, BTreeSet};
use std::sync::{LockResult, Mutex, MutexGuard, TryLockResult};

use betterlite_models::lookup::cost_map_keys::{backend_cost_map_keys, cost_map_backend_model};
use betterlite_models::model_metadata_resolution::names::{VertexModelSets, apply_aliases};
use betterlite_models::model_registration::ModelRegistry;
use betterlite_models::provider_model_sets::ProviderModelSet as Set;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_pricing::deployment::Deployment;
use betterlite_router::model_catalog_lookup::fields::text;

pub mod construction;
pub mod deployment_info;
pub mod error;
pub mod indexes;
pub mod model_info;
pub mod parts;
pub mod pre_call_inputs;
pub mod router;

mod build;
mod follow;
mod parameters;

mod tests;

pub type Memberships = BTreeMap<Set, BTreeSet<String>>;

// Each live edit holds the registry lock from registration through refresh. Start its
// OpenRouter set empty so even an unchanged ID gets recorded again by register_model.
pub struct LiveRegistry(Mutex<ModelRegistry>);

impl LiveRegistry {
    pub fn lock(&self) -> LockResult<MutexGuard<'_, ModelRegistry>> {
        let mut result = self.0.lock();
        let held = match &mut result {
            Ok(guard) => guard,
            Err(error) => error.get_mut(),
        };
        Self::begin(held);
        result
    }

    pub fn try_lock(&self) -> TryLockResult<MutexGuard<'_, ModelRegistry>> {
        let mut guard = self.0.try_lock()?;
        Self::begin(&mut guard);
        Ok(guard)
    }

    fn begin(registry: &mut ModelRegistry) {
        let providers = &mut registry.provider_sets;
        if let Some(keys) = providers.sets.remove(&Set::Openrouter) {
            let committed = providers.models_by_provider.entry("openrouter".to_owned());
            committed.or_default().extend(keys);
        }
    }
}

fn lookup_names(deployment: &Deployment<'_>, vertex: &VertexModelSets) -> Vec<String> {
    let target = deployment.target;
    let provider = target.custom_llm_provider;
    let mut names = backend_cost_map_keys(target.model, provider);
    names.extend(target.model_id.map(str::to_owned));
    for mut key in names.clone() {
        apply_aliases(&mut key, &mut None, vertex);
        names.push(key);
    }
    let tier = cost_map_backend_model(deployment.litellm_params, deployment.model_info);
    for model in [Some(target.model), tier].into_iter().flatten() {
        let mut alias = model.to_owned();
        apply_aliases(&mut alias, &mut provider.map(str::to_owned), vertex);
        names.extend([model.to_owned(), alias]);
    }
    names
}

fn live_keys(
    catalog: &DeploymentCatalog,
    prior: &Memberships,
    registry: &ModelRegistry,
    vertex: &VertexModelSets,
) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    let known = [
        prior.get(&Set::Openrouter),
        registry.provider_sets.sets.get(&Set::Openrouter),
        registry.provider_sets.models_by_provider.get("openrouter"),
    ];
    let served = catalog.models.iter();
    let specs = served.map(|spec| (&spec.litellm_params, &spec.model_info));
    let waiting = catalog.provider_unresolved.iter();
    let inputs = waiting.map(|input| (&input.litellm_params, &input.model_info));
    for (params, info) in specs.chain(inputs) {
        let Ok(deployment) = Deployment::read(params, info) else {
            continue;
        };
        let inherited = deployment.target.model_id.is_some_and(|id| {
            let name = id.split_once('/').map_or(id, |(_, rest)| rest);
            known.iter().flatten().any(|set| set.contains(name))
        });
        let normalized = inherited || text(info, "litellm_provider") == Some("openrouter");
        for key in lookup_names(&deployment, vertex) {
            if normalized {
                keys.extend(key.split_once('/').map(|(_, rest)| rest.to_owned()));
            }
            if let Some(name) = key.strip_prefix("azure/") {
                keys.insert(name.to_owned());
                keys.insert(format!("mistral/{name}"));
            }
            keys.extend(key.strip_prefix("cohere/").map(str::to_owned));
            keys.insert(key);
        }
    }
    keys
}

#[derive(Default)]
struct History {
    sets: Memberships,
    count: usize,
    bytes: usize,
}

impl History {
    fn insert(&mut self, set: Set, name: &str) -> bool {
        let names = self.sets.entry(set).or_default();
        if names.contains(name) {
            return true;
        }
        let bytes = self.bytes.saturating_add(name.len());
        if self.count >= 20_000 || bytes > 0x0200_0000 {
            return false;
        }
        names.insert(name.to_owned());
        self.count = self.count.saturating_add(1);
        self.bytes = bytes;
        true
    }
}

fn members(sets: &Memberships) -> impl Iterator<Item = (Set, &str)> + Clone {
    sets.iter()
        .flat_map(|(set, names)| names.iter().map(move |name| (*set, name.as_str())))
}

fn memberships(
    prior: &Memberships,
    registry: &ModelRegistry,
    catalog: &DeploymentCatalog,
    vertex: &VertexModelSets,
) -> Memberships {
    let providers = &registry.provider_sets;
    let committed = providers.models_by_provider.get("openrouter");
    let earlier = committed
        .into_iter()
        .flatten()
        .map(|name| (Set::Openrouter, name.as_str()));
    let now = members(&providers.sets).chain(earlier);
    let all = now.clone().chain(members(prior));
    let mut kept = History::default();
    if all.clone().all(|(set, name)| kept.insert(set, name)) {
        return kept.sets;
    }
    kept = History::default();
    let live = live_keys(catalog, prior, registry, vertex);
    let active = all.filter(|(_, name)| live.contains(*name));
    let renewed = now.clone().filter(|(set, _)| *set == Set::Openrouter);
    for (set, name) in active.chain(renewed).chain(now) {
        kept.insert(set, name);
    }
    kept.sets
}
