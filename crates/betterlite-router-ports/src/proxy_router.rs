use std::collections::{BTreeMap, BTreeSet};

use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::lookup::cost_map_keys::{backend_cost_map_keys, cost_map_backend_model};
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_registration::ModelRegistry;
use betterlite_models::provider_model_sets::{ProviderModelSet, ProviderModelSets};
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

fn known_models(catalog: &ModelCatalog) -> ProviderModelSets {
    let mut known = ProviderModelSets::default();
    known.add_known_models(catalog);
    for set in [ProviderModelSet::MistralChat, ProviderModelSet::CohereChat] {
        let names = known.sets.entry(set).or_default();
        for (alias, key) in &catalog.lookup {
            if alias != key.as_ref() && names.contains(key.as_ref()) {
                names.insert(alias.clone());
            }
        }
    }
    known
}

fn live_keys(catalog: &DeploymentCatalog, registry: &ModelRegistry) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    let mut index = ModelCostKeys::default();
    for spec in &catalog.models {
        let Ok(deployment) = Deployment::read(&spec.litellm_params, &spec.model_info) else {
            continue;
        };
        let target = deployment.target;
        let mut registrations = backend_cost_map_keys(target.model, target.custom_llm_provider);
        registrations.extend(target.model_id.map(str::to_owned));
        let provider = text(&spec.model_info, "litellm_provider").or_else(|| {
            // An off-peak schedule can inherit its provider into a differently cased ID row.
            let id = index.get_model_cost_key(&registry.model_cost, target.model_id?)?;
            let Json::Object(row) = registry.model_cost.get(&id)? else {
                return None;
            };
            text(row, "litellm_provider")
        });
        if provider == Some("openrouter") {
            keys.extend(
                registrations
                    .iter()
                    .filter_map(|key| key.split_once('/').map(|(_, rest)| rest.to_owned())),
            );
        }
        keys.extend(registrations);
        keys.insert(target.model.to_owned());
        keys.extend(
            cost_map_backend_model(&spec.litellm_params, &spec.model_info).map(str::to_owned),
        );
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
    adopted: &ModelCatalog,
    catalog: &DeploymentCatalog,
    registry: &ModelRegistry,
) -> Memberships {
    let mut combined = History::default();
    let all = || members(prior).chain(members(current));
    if all().all(|(set, name)| combined.insert(set, name)) {
        return combined.sets;
    }
    // A refresh can run before the new deployment is published. Include its new registrations too.
    let mut kept = History::default();
    let live = live_keys(catalog, registry);
    let known = known_models(adopted);
    for (set, name) in all().filter(|(_, name)| live.contains(*name)) {
        kept.insert(set, name);
    }
    let added = members(current)
        .filter(|(set, name)| prior.get(set).is_none_or(|names| !names.contains(*name)));
    for (set, name) in members(&known.sets).chain(added) {
        kept.insert(set, name);
    }
    kept.sets
}
