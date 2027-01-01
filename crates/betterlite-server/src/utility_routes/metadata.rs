use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_bedrock::model_name_normalizers::name_normalizers;
use betterlite_config::types::{Config, LiteLlmParams};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_metadata_resolution::MetadataEnvironment;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_models::source::CatalogSnapshot;
use betterlite_router_ports::proxy_router::construction::RouterCosts;
use betterlite_router_ports::proxy_router::model_info::live_snapshot::LiveCostSnapshot;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use secrecy::ExposeSecret;
use serde_json::value::RawValue;

use super::decode;

// The tables get_llm_provider and get_model_info read, built once per request from the config, the installed router's cost map and the live cost map
pub(crate) struct MetadataState {
    pub(super) catalog: Arc<ModelCatalog>,
    // litellm.model_cost: the installed router's registered map, or the live cost map with no router
    pub(crate) cost_map: Arc<ModelCostMap>,
    pub(super) costs: Option<Arc<RouterCosts>>,
    // the router's read caches, loaded before its map so a record cached there was built over this map or a newer one
    pub(super) live: Option<Arc<LiveCostSnapshot>>,
    pub(super) environment: BTreeMap<String, String>,
    pub(super) known_model_names: BTreeSet<String>,
    pub(super) custom_providers: BTreeSet<String>,
    pub(super) registry: JSONProviderRegistry,
    pub(super) policies: ProviderPolicies,
    pub(super) globals: GlobalCredentials,
}

impl MetadataState {
    // the request's one load of the store, so a swapped map reaches the next request without parsing the asset
    #[must_use]
    pub(crate) fn build(
        config: &Config,
        snapshot: &CatalogSnapshot,
        router: Option<&ProxyRouter>,
    ) -> Self {
        let live = router.map(ProxyRouter::live_snapshot);
        let costs = router.map(ProxyRouter::costs);
        let cost_map = costs.as_ref().map_or_else(
            || Arc::clone(&snapshot.cost_map),
            |installed| Arc::clone(&installed.map),
        );
        Self {
            catalog: Arc::clone(&snapshot.catalog),
            cost_map,
            costs,
            live,
            environment: environment_variables(config),
            known_model_names: config
                .model_list
                .iter()
                .map(|deployment| deployment.model_name.clone())
                .collect(),
            custom_providers: BTreeSet::new(),
            registry: JSONProviderRegistry::load(),
            policies: ProviderPolicies::default(),
            globals: GlobalCredentials::from(config),
        }
    }

    #[must_use]
    pub(crate) fn resolution(&self) -> ResolutionContext<'_> {
        ResolutionContext {
            catalog: &self.catalog,
            known_model_names: &self.known_model_names,
            custom_providers: &self.custom_providers,
            environment: &self.environment,
            registry: self.registry.clone(),
            policies: self.policies.clone(),
            globals: self.globals.clone(),
        }
    }

    // the cost map, generalizations and resolver get_model_info reads, with the Bedrock name normalizers
    #[must_use]
    pub(crate) fn environment<'state>(
        &'state self,
        resolution: &'state ResolutionContext<'state>,
    ) -> MetadataEnvironment<'state> {
        MetadataEnvironment {
            model_cost: &self.cost_map.entries,
            vertex: &self.cost_map.vertex,
            generalizations: &self.catalog.generalizations,
            resolution,
            normalizers: name_normalizers(),
        }
    }

    #[must_use]
    pub(super) fn environment_value(&self, name: &str) -> Option<String> {
        match self.environment.get(name) {
            Some(value) if !value.is_empty() => Some(value.clone()),
            Some(_) | None => None,
        }
    }
}

// `environment_variables:` is the proxy's own env source; an unset reference keeps the name only
fn environment_variables(config: &Config) -> BTreeMap<String, String> {
    config
        .environment_variables
        .iter()
        .map(|(name, value)| {
            let text = value
                .as_ref()
                .map_or_else(String::new, |secret| secret.expose_secret().to_owned());
            (name.clone(), text)
        })
        .collect()
}

// the litellm_params a Bedrock count handler reads as raw JSON values, as LiteLLM's deployment dict carries them
#[must_use]
pub(super) fn param_map(params: &LiteLlmParams) -> BTreeMap<String, Box<RawValue>> {
    let mut map = BTreeMap::new();
    let api_key = params.api_key.as_ref().map(ExposeSecret::expose_secret);
    for (key, value) in [
        ("api_base", params.api_base.as_deref()),
        ("api_key", api_key),
        ("api_version", params.api_version.as_deref()),
        ("model", params.model.as_deref()),
    ] {
        let Some(text) = value else {
            continue;
        };
        let Ok(raw) = decode::<Box<RawValue>, _>(&text) else {
            continue;
        };
        map.insert(key.to_owned(), raw);
    }
    map
}
