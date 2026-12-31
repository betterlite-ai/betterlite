use betterlite_config::types::LiteLlmParams;
use betterlite_models::provider_defaults_a::environment::EnvironmentLookup;
use betterlite_models::resolution::{ResolutionContext, ResolutionError, ResolutionRequest};
use secrecy::{ExposeSecret as _, SecretString};

use super::provider::{Resolved, resolved_provider};
use super::{OPENAI_API_BASE, OpenAiDefaults};

mod snapshot;

const ORGANIZATION: &str = "OPENAI_ORGANIZATION";

// Metadata and decision clients need the original map. A managed call supplies only this provider's reads.
pub trait DeploymentContext {
    fn environment(&self) -> &dyn EnvironmentLookup;

    fn with_provider<T, F>(
        &self,
        request: &ResolutionRequest<'_>,
        select: F,
    ) -> Result<T, ResolutionError>
    where
        F: FnOnce(&ResolutionContext<'_>) -> Result<T, ResolutionError>;
}

impl DeploymentContext for ResolutionContext<'_> {
    fn environment(&self) -> &dyn EnvironmentLookup {
        self.environment
    }

    fn with_provider<T, F>(
        &self,
        _request: &ResolutionRequest<'_>,
        select: F,
    ) -> Result<T, ResolutionError>
    where
        F: FnOnce(&ResolutionContext<'_>) -> Result<T, ResolutionError>,
    {
        select(self)
    }
}

pub(super) fn provider<C>(
    model: &str,
    custom_llm_provider: Option<&str>,
    params: &LiteLlmParams,
    context: &C,
) -> Result<Resolved, ResolutionError>
where
    C: DeploymentContext,
{
    let request = ResolutionRequest {
        model,
        custom_llm_provider,
        api_base: params.api_base.as_deref(),
        api_key: params.api_key.as_ref(),
    };
    context.with_provider(&request, |inputs| {
        resolved_provider(model, custom_llm_provider, params, inputs)
    })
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
            .lookup(ORGANIZATION)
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
        explicit
            .or_else(|| {
                self.api_keys
                    .iter()
                    .find(|key| !key.expose_secret().is_empty())
                    .cloned()
            })
            .or_else(|| {
                environment
                    .lookup("OPENAI_API_KEY")
                    .filter(|value| !value.is_empty())
                    .map(SecretString::from)
            })
    }
}
