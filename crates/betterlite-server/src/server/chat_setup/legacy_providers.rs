pub(crate) mod handler;
mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::auth_model_lists::providers::is_declared_provider;
use betterlite_config::tls::{TlsPolicy, TlsPolicyError};
use betterlite_config::types::{Config, LiteLlmParams};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_provider::legacy_dispatch::settings::{LegacyInputs, LegacySettings};
use betterlite_provider::operation::OperationError;
use betterlite_server_management::python_hooks::slots::LoadedHook;
use betterlite_server_management::python_hooks::{HooksError, PythonHooks};
use secrecy::ExposeSecret as _;

// main.py tries these two arms only after the custom_provider_map one (L6061-L6071)
const AFTER_CUSTOM_ARM: [&str; 2] = ["langgraph", "langflow"];

// what a deployment's own litellm_params set, since its resolved base and key may come from the OpenAI fallbacks
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Configured {
    pub base: bool,
    pub key: bool,
}

impl From<&LiteLlmParams> for Configured {
    fn from(params: &LiteLlmParams) -> Self {
        Self {
            base: params
                .api_base
                .as_deref()
                .is_some_and(|base| !base.is_empty()),
            key: params
                .api_key
                .as_ref()
                .is_some_and(|key| !key.expose_secret().is_empty()),
        }
    }
}

// the custom_provider_map handlers in config order, and the process settings and configured flags the legacy arms read
#[derive(Default)]
pub struct LegacyProviders {
    pub handlers: Vec<(String, LoadedHook)>,
    pub settings: Arc<LegacySettings>,
    // keyed by model_id
    pub configured: BTreeMap<String, Configured>,
}

impl LegacyProviders {
    // load_config imports every custom_handler in order, so a failed import stops startup with the handler's name
    pub async fn load(
        config: &Config,
        deployments: &[ChatDeployment],
        environment: &BTreeMap<String, String>,
        hooks: &PythonHooks,
    ) -> Result<Self, LegacyProvidersError> {
        let http2 = TlsPolicy::resolve(config, environment, None)?.http2;
        let settings = LegacySettings::from_config(config, http2);
        let handlers = hooks
            .load_custom_providers(&settings.dispatch.custom_provider_map)
            .await?;
        let configured = deployments
            .iter()
            .zip(&config.model_list)
            .map(|(resolved, entry)| {
                (
                    resolved.model_id.clone(),
                    Configured::from(&entry.litellm_params),
                )
            })
            .collect();
        Ok(Self {
            handlers,
            settings: Arc::new(settings),
            configured,
        })
    }

    // the seam a provider call reads; a deployment outside the config keeps B044's deployment-only values
    #[must_use]
    pub fn inputs(&self, deployment: &ChatDeployment) -> Option<LegacyInputs> {
        self.configured
            .get(&deployment.model_id)
            .map(|flags| self.inputs_for(*flags))
    }

    pub(crate) fn inputs_for(&self, flags: Configured) -> LegacyInputs {
        LegacyInputs {
            settings: Arc::clone(&self.settings),
            base_configured: flags.base,
            key_configured: flags.key,
        }
    }

    // main.py's loop has no break, so the last entry that names the provider serves it
    #[must_use]
    pub fn handler(&self, provider: &str) -> Option<&LoadedHook> {
        self.handlers
            .iter()
            .rfind(|(name, _hook)| name == provider)
            .map(|(_name, hook)| hook)
    }

    // a provider LiteLLM names keeps its own arm, since main.py asks custom_provider_map only after every built-in one
    pub fn custom_handler(
        &self,
        missing: OperationError,
    ) -> Result<(String, &LoadedHook), OperationError> {
        let OperationError::UnavailableAdapter { provider } = &missing else {
            return Err(missing);
        };
        if is_declared_provider(provider) && !AFTER_CUSTOM_ARM.contains(&provider.as_str()) {
            return Err(missing);
        }
        let hook = self
            .handler(provider)
            .ok_or_else(|| OperationError::UnknownProvider {
                provider: provider.clone(),
            })?;
        Ok((provider.clone(), hook))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LegacyProvidersError {
    #[error(transparent)]
    Tls(#[from] TlsPolicyError),
    #[error(transparent)]
    Hooks(#[from] HooksError),
}
