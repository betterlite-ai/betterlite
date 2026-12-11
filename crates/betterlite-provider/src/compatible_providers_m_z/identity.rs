use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::compatible_providers_m_z::Settings;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::{
    environment::EnvironmentLookup as DefaultsEnvironment,
    model::{DefaultsProvider, ProviderDefaultsRequest},
    policies::ProviderPolicies,
    resolve::resolve_provider_defaults,
};
use betterlite_models::provider_defaults_b::{
    environment::EnvironmentLookup as OtherDefaultsEnvironment, globals::GlobalCredentials,
    model::ProviderDefaultsRequest as OtherRequest,
    resolve::resolve_provider_defaults as resolve_other,
};
use secrecy::{ExposeSecret as _, SecretString};
use url::Url;

use crate::operation::OperationError;
use crate::prepared::deployment::Deployment;
use crate::regional_host_dispatch::compatible_gateway::gpt_complete_url;

const OPENAI_DEFAULT_BASE: &str = "https://api.openai.com/v1";
pub(super) const MARITALK_DEFAULT_BASE: &str = "https://chat.maritaca.ai/api";
pub(super) const NADIR_DEFAULT_BASE: &str = "https://api.getnadir.com/v1";
pub(super) const OVHCLOUD_DEFAULT_BASE: &str = "https://oai.endpoints.kepler.ai.cloud.ovh.net/v1";
pub(super) const NEBIUS_DEFAULT_BASE: &str = "api.studio.nebius.ai/v1";
pub(super) const WANDB_DEFAULT_BASE: &str = "https://api.inference.wandb.ai/v1";
pub(super) const SAMBANOVA_DEFAULT_BASE: &str = "https://api.sambanova.ai/v1";

// The OVHCloud chat dispatcher reads litellm.ovhcloud_key while its embedding branch does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Purpose {
    Chat,
    Embedding,
}

pub(super) struct Environment<'settings>(pub(super) &'settings Settings);

impl EnvironmentLookup for Environment<'_> {
    fn lookup(&self, name: &str) -> Option<String> {
        self.0
            .environment
            .get(name)
            .map(|value| value.expose_secret().to_owned())
    }
}

impl DefaultsEnvironment for Environment<'_> {
    fn lookup(&self, name: &str) -> Option<String> {
        EnvironmentLookup::lookup(self, name)
    }
}

impl OtherDefaultsEnvironment for Environment<'_> {
    fn lookup(&self, name: &str) -> Option<String> {
        EnvironmentLookup::lookup(self, name)
    }
}

pub(super) fn effective_deployment(
    provider: ProviderId,
    deployment: &Deployment,
    settings: &Settings,
    purpose: Purpose,
) -> Result<Deployment, OperationError> {
    let explicit_base = (deployment.api_base != OPENAI_DEFAULT_BASE)
        .then(|| deployment.api_base.clone())
        .filter(|base| !base.is_empty());
    let (base, key) = resolve(
        provider,
        deployment,
        explicit_base.as_deref(),
        settings,
        purpose,
    );
    let mut effective = deployment.clone();
    effective.api_key = key;
    if let Some(base) = base {
        if let Ok(endpoint) = Url::parse(&gpt_complete_url(Some(&base))) {
            effective.endpoint = endpoint;
        }
        effective.api_base = base;
    } else {
        effective.api_base.clear();
    }
    Ok(effective)
}

fn resolve(
    provider: ProviderId,
    deployment: &Deployment,
    explicit_base: Option<&str>,
    settings: &Settings,
    purpose: Purpose,
) -> (Option<String>, Option<SecretString>) {
    let environment = Environment(settings);
    if provider == ProviderId::Maritalk {
        return (
            host_base(
                explicit_base,
                settings,
                &environment,
                "MARITALK_API_BASE",
                MARITALK_DEFAULT_BASE,
            ),
            maritalk_key(deployment, settings, &environment),
        );
    }
    if provider == ProviderId::Nadir {
        return (
            host_base(
                explicit_base,
                settings,
                &environment,
                "NADIR_API_BASE",
                NADIR_DEFAULT_BASE,
            ),
            deployment.api_key.clone(),
        );
    }
    if provider == ProviderId::Ovhcloud {
        return (
            host_base(
                explicit_base,
                settings,
                &environment,
                "OVHCLOUD_API_BASE",
                OVHCLOUD_DEFAULT_BASE,
            ),
            ovhcloud_key(deployment, settings, &environment, purpose),
        );
    }
    if matches!(
        provider,
        ProviderId::Nebius | ProviderId::Wandb | ProviderId::Sambanova
    ) && purpose == Purpose::Embedding
    {
        let default_base = if provider == ProviderId::Nebius {
            NEBIUS_DEFAULT_BASE
        } else if provider == ProviderId::Wandb {
            WANDB_DEFAULT_BASE
        } else {
            SAMBANOVA_DEFAULT_BASE
        };
        let base_variable = if provider == ProviderId::Nebius {
            "NEBIUS_API_BASE"
        } else if provider == ProviderId::Wandb {
            "WANDB_API_BASE"
        } else {
            "SAMBANOVA_API_BASE"
        };
        let key_variable = if provider == ProviderId::Nebius {
            "NEBIUS_API_KEY"
        } else if provider == ProviderId::Wandb {
            "WANDB_API_KEY"
        } else {
            "SAMBANOVA_API_KEY"
        };
        let base = explicit_base
            .map(ToOwned::to_owned)
            .or_else(|| settings.common.api_base.clone())
            .or_else(|| EnvironmentLookup::lookup(environment, base_variable))
            .unwrap_or_else(|| default_base.to_owned());
        let key = deployment
            .api_key
            .clone()
            .or_else(|| settings.common.api_key.clone())
            .or_else(|| {
                EnvironmentLookup::lookup(environment, key_variable).map(SecretString::from)
            });
        return (Some(base), key);
    }
    standard_resolution(provider, deployment, explicit_base, settings, &environment)
}

fn host_base(
    explicit_base: Option<&str>,
    settings: &Settings,
    environment: &Environment<'_>,
    variable: &str,
    default_base: &str,
) -> Option<String> {
    explicit_base
        .map(ToOwned::to_owned)
        .or_else(|| settings.common.api_base.clone())
        .or_else(|| EnvironmentLookup::lookup(environment, variable))
        .or_else(|| Some(default_base.to_owned()))
}

fn maritalk_key(
    deployment: &Deployment,
    settings: &Settings,
    environment: &Environment<'_>,
) -> Option<SecretString> {
    deployment
        .api_key
        .clone()
        .or_else(|| settings.maritalk_key.clone())
        .or_else(|| {
            EnvironmentLookup::lookup(environment, "MARITALK_API_KEY").map(SecretString::from)
        })
        .or_else(|| settings.common.api_key.clone())
}

fn ovhcloud_key(
    deployment: &Deployment,
    settings: &Settings,
    environment: &Environment<'_>,
    purpose: Purpose,
) -> Option<SecretString> {
    if purpose == Purpose::Embedding {
        return deployment
            .api_key
            .clone()
            .or_else(|| settings.common.api_key.clone())
            .or_else(|| {
                EnvironmentLookup::lookup(environment, "OVHCLOUD_API_KEY").map(SecretString::from)
            });
    }
    deployment
        .api_key
        .clone()
        .or_else(|| settings.ovhcloud_key.clone())
        .or_else(|| {
            EnvironmentLookup::lookup(environment, "OVHCLOUD_API_KEY").map(SecretString::from)
        })
        .or_else(|| settings.common.api_key.clone())
}

fn standard_resolution(
    provider: ProviderId,
    deployment: &Deployment,
    explicit_base: Option<&str>,
    settings: &Settings,
    environment: &Environment<'_>,
) -> (Option<String>, Option<SecretString>) {
    let resolved = if matches!(
        provider,
        ProviderId::Zai
            | ProviderId::Novita
            | ProviderId::Nscale
            | ProviderId::Moonshot
            | ProviderId::V0
            | ProviderId::Morph
            | ProviderId::Wandb
    ) {
        resolve_other(
            OtherRequest {
                provider,
                model: deployment.model.clone(),
                api_base: explicit_base.map(str::to_owned),
                api_key: deployment.api_key.clone(),
            },
            &GlobalCredentials {
                api_key: settings.common.api_key.clone(),
                api_base: settings.common.api_base.clone(),
                ..GlobalCredentials::default()
            },
            environment,
        )
        .ok()
        .map_or((None, None), |value| (value.api_base, value.api_key))
    } else {
        resolve_provider_defaults(
            ProviderDefaultsRequest {
                provider: DefaultsProvider::Known(provider),
                model: deployment.model.clone(),
                api_base: explicit_base.map(str::to_owned),
                api_key: deployment.api_key.clone(),
            },
            environment,
            &JSONProviderRegistry::load(),
            &ProviderPolicies::default(),
        )
        .ok()
        .map_or((None, None), |value| (value.api_base, value.api_key))
    };
    let key = resolved
        .1
        .or_else(|| settings.common.api_key.clone())
        .or_else(|| settings.common.openai_key.clone())
        .or_else(|| settings.common.openai_api_key.clone());
    (resolved.0, key)
}
