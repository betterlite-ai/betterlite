use std::collections::BTreeSet;
use std::sync::Arc;

use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_provider::identity::spend_proxy::{
    DeploymentIdentity, ProxySelection, deployment_provider,
};
use betterlite_router::catalog_updates::catalog::{CatalogHandle, DeploymentCatalog};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::routing_budgets::ProviderLookup;

use super::Providers;
use crate::spend::activity::deployments::{
    DeploymentProviders as _, LiveDeployments, ProviderResolution,
};
use crate::state::ServerState;

pub(super) fn providers(state: &ServerState) -> Providers {
    let config = &state.config;
    let proxy = &config.sections.proxy_provider_options;
    Providers {
        selection: ProxySelection {
            environment: proxy.environment_use_litellm_proxy,
            global: proxy.global_use_litellm_proxy,
        },
        resolution: ProviderResolution {
            model_cost: Arc::clone(&state.shared.model_cost),
            known_model_names: config
                .model_list
                .iter()
                .map(|row| row.model_name.clone())
                .collect(),
            // Only custom_provider_map registers prefixes. B10006 owns that setting.
            custom_providers: BTreeSet::new(),
            registry: JSONProviderRegistry::load(),
            environment: state.shared.environment.clone(),
            globals: GlobalCredentials::from(config),
            policies: ProviderPolicies::default(),
        },
    }
}

impl ProviderLookup for Providers {
    fn lookup(&self, deployments: &[DeploymentSpec]) -> Vec<Option<String>> {
        if !deployments
            .iter()
            .any(|row| row.litellm_params.contains_key("api_base"))
        {
            let snapshot = self.resolution.model_cost.load();
            let context = self.resolution.context(&snapshot);
            return deployments
                .iter()
                .map(|row| {
                    let identity = DeploymentIdentity::from_litellm_params(&row.litellm_params);
                    deployment_provider(&identity, self.selection, &context)
                })
                .collect();
        }
        // Live spend attribution reads by ID, but budget candidates can have missing or duplicate IDs.
        let mut catalog = DeploymentCatalog::default();
        for (index, row) in deployments.iter().enumerate() {
            catalog.id_index.insert(index.to_string(), index);
            catalog.models.push(row.clone());
        }
        let live = LiveDeployments {
            catalog: CatalogHandle::from_pointee(catalog),
            resolution: self.resolution.clone(),
            selection: self.selection,
        };
        live.catalog
            .load_full()
            .id_index
            .keys()
            .map(|key| live.provider_for(key).ok().flatten())
            .collect()
    }
}
