use betterlite_config::types::LiteLlmParams;
use betterlite_models::provider_defaults_a::environment::EnvironmentLookup;
use betterlite_models::provider_defaults_a::error::ProviderDefaultsError;
use betterlite_models::resolution::{
    ResolutionContext, ResolutionError, ResolutionRequest, resolve,
};
use secrecy::{ExposeSecret as _, SecretString};

use super::provider::{Resolved, resolved_provider};
use super::{OPENAI_API_BASE, OpenAiDefaults, Provider};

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
        let mut selected = Resolved {
            provider: Provider::Unsupported {
                model: model.to_owned(),
            },
            openai_chain: false,
            api_key: params.api_key.clone(),
            api_base: params.api_base.clone(),
        };
        let resolved = match resolve(&request, self) {
            Ok(found) => found,
            Err(ResolutionError::DefaultsA {
                source: ProviderDefaultsError::MissingMantleEndpoint,
            }) => return Ok(Selection(selected)),
            Err(error) => return Err(error),
        };
        let slug = resolved.provider.slug();
        selected.openai_chain =
            matches!(slug, "openai" | "text-completion-openai" | "litellm_proxy");
        selected.api_key = resolved.api_key.or(selected.api_key);
        selected.api_base = resolved.api_base.or(selected.api_base);
        // The adapter reads the slug from the stored model, even when only the endpoint identified it.
        if slug == "openai" {
            selected.provider = Provider::OpenAi {
                model: resolved.model,
            };
        } else if declared != Some(slug) && !model.starts_with(&format!("{slug}/")) {
            selected.provider = Provider::Unsupported {
                model: format!("{slug}/{}", resolved.model),
            };
        }
        Ok(Selection(selected))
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
    let organization = defaults.organization.clone().or_else(|| {
        environment
            .lookup("OPENAI_ORGANIZATION")
            .filter(|value| !value.is_empty())
    });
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
            .or_else(|| {
                ["OPENAI_BASE_URL", "OPENAI_API_BASE"]
                    .into_iter()
                    .find_map(|name| environment.lookup(name).filter(|value| !value.is_empty()))
            })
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
        if let Some(key) = self
            .api_keys
            .iter()
            .find(|key| !key.expose_secret().is_empty())
        {
            return Some(key.clone());
        }
        environment
            .secret("OPENAI_API_KEY")
            .filter(|value| !value.expose_secret().is_empty())
    }
}
