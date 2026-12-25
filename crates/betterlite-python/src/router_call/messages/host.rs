use std::collections::{BTreeMap, BTreeSet};

use betterlite_anthropic::credentials::{ANTHROPIC_VERSION, AnthropicSettings};
use betterlite_config::sections::anthropic_capability_catalog::Settings as Budgets;
use betterlite_config::sections::anthropic_credentials::Settings as CredentialSettings;
use betterlite_context::anthropic_catalog_lookup::candidates::CandidatePatterns;
use betterlite_core::cost::completion::lookup::NoHfConfig;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::fireworks_catalog_metadata::Catalog;
use betterlite_models::model_metadata_resolution::hf_config::{HF_CONFIG_BASE_URL, HfConfigClient};
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_provider::api::messages_native_prepare::anthropic_send::host::AnthropicMessagesHost;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};

use super::MessagesBuildError;

#[cfg_attr(test, mutants::skip)]
pub(super) fn build(
    client: ProxiedClient,
    environment: BTreeMap<String, String>,
) -> Result<AnthropicMessagesHost, MessagesBuildError> {
    let credentials = CredentialSettings::resolve_environment(&environment)
        .map_err(|source| MessagesBuildError::Credentials(Box::new(source)))?;
    let bytes = (BundledCatalog::default().asset)()?;
    let source = serde_json::from_slice(&bytes).map_err(MessagesBuildError::CatalogJson)?;
    let map = ModelCostMap::parse(&bytes)?;
    Ok(AnthropicMessagesHost {
        budgets: Budgets::default(),
        hf: hf_client(),
        credentials: GlobalCredentials::default(),
        custom_providers: BTreeSet::new(),
        known_model_names: BTreeSet::new(),
        environment,
        provider_catalog: Catalog::new(),
        patterns: CandidatePatterns::new()?,
        source,
        map,
        catalog: BundledCatalog::default().get(),
        redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)?,
        client,
        settings: settings_of(credentials),
    })
}

#[cfg_attr(test, mutants::skip)]
fn settings_of(credentials: CredentialSettings) -> AnthropicSettings {
    AnthropicSettings {
        anthropic_version: ANTHROPIC_VERSION.to_owned(),
        use_bearer_for_custom_base: credentials.use_bearer_for_custom_base,
        api_base: credentials.api_base,
        auth_token: credentials.auth_token,
        api_key: credentials.api_key,
    }
}

#[cfg_attr(test, mutants::skip)]
fn hf_client() -> HfConfigClient<NoHfConfig> {
    HfConfigClient {
        base_url: HF_CONFIG_BASE_URL.to_owned(),
        client: NoHfConfig,
    }
}
