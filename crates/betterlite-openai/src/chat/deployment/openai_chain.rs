use betterlite_config::types::LiteLlmParams;
use betterlite_models::provider_defaults_a::environment::{EnvironmentLookup, first_set};
use betterlite_models::provider_defaults_a::error::ProviderDefaultsError;
use betterlite_models::resolution::{
    ResolutionContext, ResolutionError, ResolutionRequest, resolve,
};
use secrecy::{ExposeSecret as _, SecretString};

use super::provider::{Resolved, resolved_provider};
use super::{OPENAI_API_BASE, OpenAiDefaults, Provider};

pub const OPENAI_ORGANIZATION: &str = "OPENAI_ORGANIZATION";

pub struct Selection(pub(super) Resolved);

pub trait DeploymentContext {
    fn environment(&self) -> &dyn EnvironmentLookup;

    fn provider(
        &self,
        model: &str,
        declared: Option<&str>,
        params: &LiteLlmParams,
    ) -> Result<Selection, ResolutionError>;
}

impl DeploymentContext for ResolutionContext<'_> {
    fn environment(&self) -> &dyn EnvironmentLookup {
        self.environment
    }

    fn provider(
        &self,
        model: &str,
        declared: Option<&str>,
        params: &LiteLlmParams,
    ) -> Result<Selection, ResolutionError> {
        resolved_provider(model, declared, params, self).map(Selection)
    }
}

impl DeploymentContext for ResolutionContext<'_, dyn EnvironmentLookup + '_> {
    fn environment(&self) -> &dyn EnvironmentLookup {
        self.environment
    }

    fn provider(
        &self,
        model: &str,
        declared: Option<&str>,
        params: &LiteLlmParams,
    ) -> Result<Selection, ResolutionError> {
        let request = ResolutionRequest {
            model,
            custom_llm_provider: declared,
            api_base: params.api_base.as_deref(),
            api_key: params.api_key.as_ref(),
        };
        let unchanged = || Provider::Unsupported {
            model: model.to_owned(),
        };
        let found = match resolve(&request, self) {
            Ok(found) => found,
            Err(ResolutionError::DefaultsA {
                source: ProviderDefaultsError::MissingMantleEndpoint,
            }) => {
                return Ok(Selection(Resolved {
                    provider: unchanged(),
                    openai_chain: false,
                    api_key: params.api_key.clone(),
                    api_base: params.api_base.clone(),
                }));
            }
            Err(error) => return Err(error),
        };
        let slug = found.provider.slug();
        // An explicit declaration takes precedence over a provider-like prefix in the model name.
        let original = declared
            .filter(|name| !name.is_empty())
            .or_else(|| model.split_once('/').map(|(prefix, _)| prefix));
        let provider = match slug {
            "openai" => Provider::OpenAi { model: found.model },
            _ if original == Some(slug) => unchanged(),
            _ => Provider::Unsupported {
                model: format!("{slug}/{}", found.model),
            },
        };
        Ok(Selection(Resolved {
            provider,
            openai_chain: matches!(slug, "openai" | "text-completion-openai" | "litellm_proxy"),
            api_key: found.api_key.or_else(|| params.api_key.clone()),
            api_base: found.api_base.or_else(|| params.api_base.clone()),
        }))
    }
}

pub(super) fn apply(
    resolved: &mut Resolved,
    defaults: &OpenAiDefaults,
    environment: &dyn EnvironmentLookup,
) -> Option<String> {
    if !resolved.openai_chain {
        return None;
    }
    resolved.api_base = Some(
        defaults
            .base(resolved.api_base.take(), environment)
            .unwrap_or_else(|| OPENAI_API_BASE.to_owned()),
    );
    let organization = defaults
        .organization
        .clone()
        .or_else(|| first_set(environment, &[OPENAI_ORGANIZATION]));
    resolved.api_key = defaults.key(resolved.api_key.take(), environment);
    organization
}

impl OpenAiDefaults {
    #[must_use]
    pub fn base(
        &self,
        explicit: Option<String>,
        environment: &dyn EnvironmentLookup,
    ) -> Option<String> {
        explicit
            .filter(|value| !value.is_empty())
            .or_else(|| self.api_bases.iter().find(|base| !base.is_empty()).cloned())
            .or_else(|| first_set(environment, &["OPENAI_BASE_URL", "OPENAI_API_BASE"]))
    }

    #[must_use]
    pub fn key(
        &self,
        explicit: Option<SecretString>,
        environment: &dyn EnvironmentLookup,
    ) -> Option<SecretString> {
        if explicit.is_some() {
            return explicit;
        }
        let mut configured = self.api_keys.iter();
        if let Some(key) = configured.find(|key| !key.expose_secret().is_empty()) {
            return Some(key.clone());
        }
        environment.first_secret(&["OPENAI_API_KEY"])
    }
}
