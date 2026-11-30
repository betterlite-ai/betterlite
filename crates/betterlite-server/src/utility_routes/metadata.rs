use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_bedrock::model_name_normalizers::name_normalizers;
use betterlite_config::types::{Config, LiteLlmParams};
use betterlite_models::catalog::{BundledCatalog, ModelCatalog};
use betterlite_models::entry::ModelFields;
use betterlite_models::fireworks_catalog_metadata::{
    Catalog as FireworksCatalog, MODEL_COST_KEY_PREFIX,
};
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_metadata_resolution::hf_config::{
    HF_CONFIG_BASE_URL, HfConfigClient, NoHfConfig,
};
use betterlite_models::model_metadata_resolution::names::{ModelCostMap, NameNormalizers};
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use secrecy::ExposeSecret as _;
use serde_json::value::RawValue;

use super::UtilityRouteError;

// The tables get_llm_provider and get_model_info read, built once per request from the config and the
// bundled catalog; no module-level cache may hold them.
pub struct MetadataState {
    pub catalog: Arc<ModelCatalog>,
    pub cost_map: ModelCostMap,
    environment: BTreeMap<String, String>,
    known_model_names: BTreeSet<String>,
    custom_providers: BTreeSet<String>,
    registry: JSONProviderRegistry,
    policies: ProviderPolicies,
    globals: GlobalCredentials,
}

impl MetadataState {
    pub fn build(config: &Config, catalog: Arc<ModelCatalog>) -> Result<Self, UtilityRouteError> {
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
    pub fn resolution(&self) -> ResolutionContext<'_> {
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

    #[must_use]
    pub fn hf_client(&self) -> HfConfigClient<NoHfConfig> {
        HfConfigClient {
            client: NoHfConfig,
            base_url: HF_CONFIG_BASE_URL.to_owned(),
        }
    }

    #[must_use]
    pub fn normalizers(&self) -> NameNormalizers {
        name_normalizers()
    }

    // B175's provider overlays only read a catalog for fireworks_ai, and only the fireworks keys there.
    #[must_use]
    pub fn fireworks_catalog(&self, provider: Option<&str>, model: &str) -> FireworksCatalog {
        if provider != Some("fireworks_ai") {
            return FireworksCatalog::new();
        }
        self.cost_map
            .entries
            .iter()
            .filter(|(key, _)| key.starts_with(MODEL_COST_KEY_PREFIX) || key.as_str() == model)
            .filter_map(|(key, raw)| {
                let fields: ModelFields = serde_json::from_str(raw.get()).ok()?;
                Some((key.clone(), fields))
            })
            .collect()
    }

    #[must_use]
    pub fn environment_value(&self, name: &str) -> Option<String> {
        self.environment
            .get(name)
            .filter(|value| !value.is_empty())
            .cloned()
    }
}

// `environment_variables:` is the proxy's own env source; an unset reference keeps the name only.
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

// The litellm_params a count handler reads as raw JSON values, as LiteLLM's deployment dict carries them.
#[must_use]
pub fn param_map(params: &LiteLlmParams) -> BTreeMap<String, Box<RawValue>> {
    let mut map = BTreeMap::new();
    for (key, value) in [
        ("api_base", params.api_base.clone()),
        (
            "api_key",
            params
                .api_key
                .as_ref()
                .map(|key| key.expose_secret().to_owned()),
        ),
        ("api_version", params.api_version.clone()),
        ("model", params.model.clone()),
    ] {
        let Some(text) = value else {
            continue;
        };
        if let Ok(raw) = RawValue::from_string(
            serde_json::to_string(&text).unwrap_or_else(|_error| String::from("null")),
        ) {
            map.insert(key.to_owned(), raw);
        }
    }
    map
}

fn internal(error: &dyn std::fmt::Display) -> UtilityRouteError {
    UtilityRouteError::internal(error.to_string())
}
