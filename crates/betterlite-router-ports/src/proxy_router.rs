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
    let known = [prior, &registry.provider_sets.sets].map(|sets| sets.get(&Set::Openrouter));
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

// The names OpenRouter registration adds for each OpenRouter price, folded the way cost keys match.
fn priced_openrouter(registry: &ModelRegistry) -> BTreeSet<String> {
    let rows = registry.model_cost.iter();
    rows.filter_map(|(key, value)| {
        let Json::Object(row) = value else {
            return None;
        };
        let name = key.split_once('/').map_or(key.as_str(), |(_, rest)| rest);
        (text(row, "litellm_provider") == Some("openrouter")).then(|| name.to_lowercase())
    })
    .collect()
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
    // Refresh precedes publication. A pending deployment's OpenRouter names are new or priced under any casing.
    let priced = priced_openrouter(registry);
    let renewed = now.clone().filter(|(set, _)| *set == Set::Openrouter);
    let known = prior.get(&Set::Openrouter);
    let unseen = renewed
        .clone()
        .filter(|(_, name)| known.is_none_or(|names| !names.contains(*name)));
    let pending = renewed
        .clone()
        .filter(|(_, name)| priced.contains(&name.to_lowercase()));
    for (set, name) in active
        .chain(unseen)
        .chain(pending)
        .chain(renewed)
        .chain(now)
    {
        kept.insert(set, name);
    }
    kept.sets
}
