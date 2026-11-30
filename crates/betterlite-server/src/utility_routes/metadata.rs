use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_config::types::{Config, LiteLlmParams};
use betterlite_models::catalog::{BundledCatalog, ModelCatalog};
use betterlite_models::entry::ModelFields;
use betterlite_models::fireworks_catalog_metadata::{
    Catalog as FireworksCatalog, MODEL_COST_KEY_PREFIX,
};
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use secrecy::ExposeSecret;
use serde_json::value::RawValue;

use super::UtilityRouteError;
use super::decode;
use super::internal;

// The tables get_llm_provider and get_model_info read, built once per request from the config and the bundled catalog
pub(super) struct MetadataState {
    pub(super) catalog: Arc<ModelCatalog>,
    pub(super) cost_map: ModelCostMap,
    pub(super) environment: BTreeMap<String, String>,
    pub(super) known_model_names: BTreeSet<String>,
    pub(super) custom_providers: BTreeSet<String>,
    pub(super) registry: JSONProviderRegistry,
    pub(super) policies: ProviderPolicies,
    pub(super) globals: GlobalCredentials,
}

impl MetadataState {
    pub(super) fn build(
        config: &Config,
        catalog: Arc<ModelCatalog>,
    ) -> Result<Self, UtilityRouteError> {
        let bytes = (BundledCatalog::default().asset)().map_err(|error| internal(&error))?;
        let cost_map = ModelCostMap::parse(&bytes).map_err(|error| internal(&error))?;
        let sdk = &config.sections.resource_sdk_settings;
        Ok(Self {
            catalog,
            cost_map,
            environment: environment_variables(config),
            known_model_names: config
                .model_list
                .iter()
                .map(|deployment| deployment.model_name.clone())
                .collect(),
            custom_providers: BTreeSet::new(),
            registry: JSONProviderRegistry::load(),
            policies: ProviderPolicies::default(),
            globals: GlobalCredentials {
                api_key: sdk.api_key.clone(),
                api_base: sdk.api_base.clone(),
                xai_key: None,
                inception_key: None,
                lemonade_key: None,
            },
        })
    }

    #[must_use]
    pub(super) fn resolution(&self) -> ResolutionContext<'_> {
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

    // B175's provider overlays read a catalog only for fireworks_ai, and only its prefixed keys and this model
    #[must_use]
    pub(super) fn fireworks_catalog(
        &self,
        provider: Option<&str>,
        model: &str,
    ) -> FireworksCatalog {
        if provider != Some("fireworks_ai") {
            return FireworksCatalog::new();
        }
        self.cost_map
            .entries
            .iter()
            .filter(|(key, _)| key.starts_with(MODEL_COST_KEY_PREFIX) || key.as_str() == model)
            .filter_map(|(key, raw)| {
                let fields = serde_json::from_str::<ModelFields>(raw.get()).ok()?;
                Some((key.clone(), fields))
            })
            .collect()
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
