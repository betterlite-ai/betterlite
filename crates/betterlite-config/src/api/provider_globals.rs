use betterlite_models::provider_defaults_b::globals::GlobalCredentials;

use crate::types::Config;

mod tests;

// LiteLLM's module settings, read once per deployment at startup: each section resolves its own litellm_settings keys.
impl From<&Config> for GlobalCredentials {
    fn from(config: &Config) -> Self {
        let sdk = &config.sections.resource_sdk_settings;
        Self {
            api_key: sdk.api_key.clone(),
            api_base: sdk.api_base.clone(),
            xai_key: config.sections.xai_identity.xai_key.clone(),
            inception_key: config.sections.agent_host_settings.inception_key.clone(),
            lemonade_key: config.sections.self_hosted_dispatch.lemonade_key.clone(),
        }
    }
}
