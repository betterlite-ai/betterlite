use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_azure::credentials::source::CredentialSources;
use betterlite_config::sections::foundry_credentials::{
    API_BASE_VAR as FOUNDRY_API_BASE_VARIABLE, API_KEY_VAR as FOUNDRY_API_KEY_VARIABLE,
};
use betterlite_config::types::Config;
use betterlite_provider::azure_dispatch::call::{Composition, Globals};
use secrecy::ExposeSecret as _;

use crate::state::shared::Shared;

// the Azure composition the config builds; only the azure_ai adapter reads its startup map, since an Azure call reads its names per call
#[must_use]
pub fn build(config: &Config) -> Composition {
    let section = &config.sections.azure_provider_globals;
    let mut environment = BTreeMap::new();
    // the azure_ai adapter reads AZURE_AI_API_BASE and AZURE_AI_API_KEY from the same composition
    let foundry = &config.sections.foundry_credentials;
    if let Some(value) = &foundry.api_base {
        environment.insert(FOUNDRY_API_BASE_VARIABLE.to_owned(), value.clone());
    }
    if let Some(value) = &foundry.api_key {
        environment.insert(
            FOUNDRY_API_KEY_VARIABLE.to_owned(),
            value.expose_secret().to_owned(),
        );
    }
    let mut composition = Composition::from_environment(environment);
    composition.globals = Globals {
        api_base: section.globals.api_base.clone(),
        api_version: section.globals.api_version.clone(),
        api_key: section.globals.api_key.clone(),
        azure_key: section.globals.azure_key.clone(),
        headers: section.globals.headers.clone(),
        // the endpoints section already resolves litellm_settings.AZURE_DEFAULT_API_VERSION and its default
        azure_default_api_version: Some(
            config
                .sections
                .azure_endpoints
                .azure_default_api_version
                .clone(),
        ),
    };
    composition
}

pub struct Slot {
    pub(crate) sources: Option<Arc<dyn CredentialSources + Send + Sync>>,
    pub composition: Arc<Composition>,
}

impl Slot {
    // every Azure call the server prepares reads AZURE_API_KEY and its siblings through the shared live reader
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        let mut composition = build(config);
        composition.live_secrets = Some(shared.live_secrets.clone());
        Self {
            composition: Arc::new(composition),
            sources: None,
        }
    }
}

mod tests;
