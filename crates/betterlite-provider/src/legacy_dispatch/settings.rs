mod tests;

use std::sync::Arc;

use betterlite_config::sections::embedding_provider_settings::Headers;
use betterlite_config::sections::proxy_custom_dispatch::Settings as DispatchSettings;
use betterlite_config::sections::proxy_provider_options::Settings as ProxyOptions;
use betterlite_config::types::Config;
use secrecy::SecretString;

use super::error::LegacyError;
use crate::operation::OperationError;

// The process settings main.py's legacy, custom and aiohttp arms fall back to when a deployment sets no value itself
#[derive(Debug, Clone, Default)]
pub struct LegacySettings {
    // litellm.aleph_alpha_key, the Aleph Alpha variables and the custom_provider_map entries
    pub dispatch: DispatchSettings,
    // LITELLM_PROXY_API_BASE and LITELLM_PROXY_API_KEY, which ChatDeployment::resolve_with already applies as get_llm_provider does
    pub proxy: ProxyOptions,
    // litellm.api_base
    pub api_base: Option<String>,
    // litellm.api_key
    pub api_key: Option<SecretString>,
    // litellm.openai_key
    pub openai_key: Option<SecretString>,
    // litellm.headers, which a custom handler gets when the call sends none
    pub headers: Headers,
    // TlsPolicy's resolved litellm.http2, which the aiohttp arm warns about
    pub http2: bool,
}

impl LegacySettings {
    #[must_use]
    pub fn from_config(config: &Config, http2: bool) -> Self {
        let sections = &config.sections;
        let sdk = &sections.resource_sdk_settings;
        Self {
            dispatch: sections.proxy_custom_dispatch.clone(),
            proxy: sections.proxy_provider_options.clone(),
            api_base: sdk.api_base.clone(),
            api_key: sdk.api_key.clone(),
            openai_key: sdk.openai_key.clone(),
            headers: sections.embedding_provider_settings.headers.clone(),
            http2,
        }
    }
}

// A deployment's resolved base and key may come from the OpenAI fallbacks, so the flags say what its litellm_params set itself
#[derive(Debug, Clone)]
pub struct LegacyInputs {
    pub settings: Arc<LegacySettings>,
    pub base_configured: bool,
    pub key_configured: bool,
}

impl LegacyInputs {
    // main.py L3009-L3015: the deployment's key, litellm.aleph_alpha_key, ALEPH_ALPHA_API_KEY, ALEPHALPHA_API_KEY, litellm.api_key
    pub(super) fn aleph_key(&self, own: Option<&SecretString>) -> Option<SecretString> {
        let supplied = own.filter(|_key| self.key_configured);
        self.settings
            .dispatch
            .resolve_aleph_alpha_key(supplied, self.settings.api_key.as_ref())
    }

    // main.py L3017-L3019: the deployment's base, litellm.api_base, ALEPH_ALPHA_API_BASE, then the provider's host
    pub(super) fn aleph_base(&self, own: &str) -> String {
        let supplied = self.base_configured.then_some(own);
        self.settings
            .dispatch
            .resolve_aleph_alpha_base(supplied, self.settings.api_base.as_deref())
    }

    // main.py L4924-L4926: litellm.api_base comes before the deployment's own base, and with neither the request fails
    pub(super) fn custom_base<'base>(
        &'base self,
        own: &'base str,
    ) -> Result<&'base str, OperationError> {
        let global = self
            .settings
            .api_base
            .as_deref()
            .filter(|base| !base.is_empty());
        let configured = self
            .base_configured
            .then_some(own)
            .filter(|base| !base.is_empty());
        global
            .or(configured)
            .ok_or_else(|| OperationError::from(LegacyError::CustomBase))
    }
}
