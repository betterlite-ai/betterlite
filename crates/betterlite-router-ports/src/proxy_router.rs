use std::collections::{BTreeMap, BTreeSet};

use betterlite_models::lookup::cost_map_keys::{backend_cost_map_keys, cost_map_backend_model};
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

type Memberships = BTreeMap<Set, BTreeSet<String>>;
// A retained name can be absent from the last published registry and reappear during an upsert.
pub type Retained = BTreeMap<Set, BTreeMap<String, bool>>;

const MEMBER_LIMIT: usize = 20_000;
const NAME_BYTES: usize = 0x0200_0000;

fn live_keys(
    catalog: &DeploymentCatalog,
    prior: &Retained,
    current: &Memberships,
) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    let known = prior.get(&Set::Openrouter);
    let registered = current.get(&Set::Openrouter);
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
            known.is_some_and(|names| names.contains_key(name))
                || registered.is_some_and(|names| names.contains(name))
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
    let mut prefixes = BTreeSet::new();
    for key in &keys {
        if let Some(name) = key.strip_prefix("azure/") {
            prefixes.insert(name.to_owned());
            prefixes.insert(format!("mistral/{name}"));
        }
        if let Some(name) = key.strip_prefix("cohere/") {
            prefixes.insert(name.to_owned());
        }
    }
    keys.extend(prefixes);
    keys
}

#[derive(Default)]
struct History {
    sets: Retained,
    count: usize,
    bytes: usize,
}

impl History {
    fn insert(&mut self, set: Set, name: &str, active: bool) -> bool {
        let names = self.sets.entry(set).or_default();
        if names.contains_key(name) {
            return true;
        }
        let bytes = self.bytes.saturating_add(name.len());
        if self.count >= MEMBER_LIMIT || bytes > NAME_BYTES {
            return false;
        }
        names.insert(name.to_owned(), active);
        self.count = self.count.saturating_add(1);
        self.bytes = bytes;
        true
    }
}

fn memberships(prior: &Retained, current: &Memberships, catalog: &DeploymentCatalog) -> Retained {
    let now = current
        .iter()
        .flat_map(|(set, names)| names.iter().map(move |name| (*set, name, true)));
    let old = prior
        .iter()
        .flat_map(|(set, names)| names.keys().map(move |name| (*set, name, false)));
    let mut kept = History::default();
    let all = now.clone().chain(old);
    if all
        .clone()
        .all(|(set, name, active)| kept.insert(set, name, active))
    {
        return kept.sets;
    }
    kept = History::default();
    let live = live_keys(catalog, prior, current);
    for (set, name, active) in all.filter(|(_, name, _)| live.contains(*name)) {
        kept.insert(set, name, active);
    }
    // Refresh precedes deployment publication. New and reactivated pairs beat inactive catalog rows.
    let pending = now
        .clone()
        .filter(|(set, name, _)| prior.get(set).and_then(|names| names.get(*name)) != Some(&true));
    for (set, name, _) in pending.chain(now) {
        kept.insert(set, name, true);
    }
    kept.sets
}
