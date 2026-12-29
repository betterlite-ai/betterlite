use std::collections::{BTreeMap, BTreeSet};

use betterlite_models::decisions::Json;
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

const MEMBER_LIMIT: usize = 20_000;
const NAME_BYTES: usize = 0x0200_0000;

fn lookup_names(deployment: &Deployment<'_>, vertex: &VertexModelSets) -> Vec<String> {
    let target = deployment.target;
    let provider = target.custom_llm_provider;
    let mut keys = backend_cost_map_keys(target.model, provider);
    keys.extend(target.model_id.map(str::to_owned));
    let mut names = keys.clone();
    for key in &mut keys {
        apply_aliases(key, &mut None, vertex);
    }
    names.extend(keys);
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
    let sources = [prior, &registry.provider_sets.sets];
    let known = sources
        .into_iter()
        .filter_map(|sets| sets.get(&Set::Openrouter));
    for spec in &catalog.models {
        let Ok(deployment) = Deployment::read(&spec.litellm_params, &spec.model_info) else {
            continue;
        };
        let inherited = deployment.target.model_id.is_some_and(|id| {
            let name = id.split_once('/').map_or(id, |(_, rest)| rest);
            known.clone().any(|names| names.contains(name))
        });
        let normalized =
            inherited || text(&spec.model_info, "litellm_provider") == Some("openrouter");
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
        if self.count >= MEMBER_LIMIT || bytes > NAME_BYTES {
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
    let now = members(&registry.provider_sets.sets);
    let all = now.clone().chain(members(prior));
    let mut kept = History::default();
    if all.clone().all(|(set, name)| kept.insert(set, name)) {
        return kept.sets;
    }
    kept = History::default();
    let live = live_keys(catalog, prior, registry, vertex);
    let active = all.filter(|(_, name)| live.contains(*name));
    // Refresh precedes publication. Protect normalized registrations even if the pair already existed.
    let mut pending = BTreeSet::<&str>::new();
    for (key, value) in &registry.model_cost {
        if let Json::Object(row) = value {
            let id = text(row, "id");
            pending.extend(id);
            if text(row, "litellm_provider") == Some("openrouter") {
                let name = id.unwrap_or(key);
                pending.extend(name.split_once('/').map(|(_, rest)| rest));
            }
        }
    }
    let renewed = now.clone().filter(|(_, name)| pending.contains(*name));
    for (set, name) in active.chain(renewed).chain(now) {
        kept.insert(set, name);
    }
    kept.sets
}
