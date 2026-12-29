use std::collections::{BTreeMap, BTreeSet};

use betterlite_models::lookup::cost_map_keys::{backend_cost_map_keys, cost_map_backend_model};
use betterlite_models::provider_model_sets::ProviderModelSet;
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

pub type Memberships = BTreeMap<ProviderModelSet, BTreeSet<String>>;

const MEMBER_LIMIT: usize = 20_000;
const NAME_BYTES: usize = 0x0200_0000;

fn live_keys(catalog: &DeploymentCatalog, sets: [&Memberships; 2]) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    let openrouter = sets.map(|set| set.get(&ProviderModelSet::Openrouter));
    for spec in &catalog.models {
        let Ok(deployment) = Deployment::read(&spec.litellm_params, &spec.model_info) else {
            continue;
        };
        let target = deployment.target;
        let mut registrations = backend_cost_map_keys(target.model, target.custom_llm_provider);
        registrations.extend(target.model_id.map(str::to_owned));
        // Registration records the supplied ID even when a later row overwrites its cost key.
        let inherited = target.model_id.is_some_and(|id| {
            let name = id.split_once('/').map_or(id, |(_, rest)| rest);
            openrouter
                .iter()
                .flatten()
                .any(|names| names.contains(name))
        });
        if inherited || text(&spec.model_info, "litellm_provider") == Some("openrouter") {
            for key in &registrations {
                keys.extend(key.split_once('/').map(|(_, rest)| rest.to_owned()));
            }
        }
        keys.extend(registrations);
        keys.insert(target.model.to_owned());
        let tier = cost_map_backend_model(&spec.litellm_params, &spec.model_info);
        keys.extend(tier.map(str::to_owned));
    }
    keys.extend(prefix_keys(&keys));
    keys
}

fn prefix_keys(keys: &BTreeSet<String>) -> BTreeSet<String> {
    let mut prefixes = BTreeSet::new();
    for key in keys {
        if let Some(name) = key.strip_prefix("azure/") {
            prefixes.insert(name.to_owned());
            prefixes.insert(format!("mistral/{name}"));
        }
        if let Some(name) = key.strip_prefix("cohere/") {
            prefixes.insert(name.to_owned());
        }
    }
    prefixes
}

#[derive(Default)]
struct History {
    sets: Memberships,
    count: usize,
    bytes: usize,
}

impl History {
    fn insert(&mut self, set: ProviderModelSet, name: &str) -> bool {
        let names = self.sets.entry(set).or_default();
        if names.contains(name) {
            return true;
        }
        let bytes = self.bytes.saturating_add(name.len());
        if self.count >= MEMBER_LIMIT || bytes > NAME_BYTES {
            return false;
        }
        names.insert(name.to_owned());
        self.count = self.count.saturating_add(1);
        self.bytes = bytes;
        true
    }
}

fn members(sets: &Memberships) -> impl Iterator<Item = (ProviderModelSet, &str)> {
    sets.iter()
        .flat_map(|(set, names)| names.iter().map(move |name| (*set, name.as_str())))
}

fn memberships(
    prior: &Memberships,
    current: &Memberships,
    catalog: &DeploymentCatalog,
) -> Memberships {
    let mut combined = History::default();
    let all = || members(prior).chain(members(current));
    if all().all(|(set, name)| combined.insert(set, name)) {
        return combined.sets;
    }
    // A refresh can run before the new deployment is published. Include its new registrations too.
    let mut kept = History::default();
    let live = live_keys(catalog, [prior, current]);
    for (set, name) in all().filter(|(_, name)| live.contains(*name)) {
        kept.insert(set, name);
    }
    for (set, name) in members(current) {
        kept.insert(set, name);
    }
    kept.sets
}
