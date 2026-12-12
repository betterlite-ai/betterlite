use std::io::Error as IoError;

use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::compatible_providers_m_z::Settings;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::{
    environment::EnvironmentLookup as DefaultsEnvironment,
    model::{DefaultsProvider, ProviderDefaultsRequest, ResolvedProvider as KnownResolved},
    policies::ProviderPolicies,
    resolve::resolve_provider_defaults,
};
use betterlite_models::provider_defaults_b::{
    environment::EnvironmentLookup as OtherDefaultsEnvironment, globals::GlobalCredentials,
    model::ProviderDefaultsRequest as OtherRequest, model::ResolvedProvider as OtherResolved,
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

struct Lookup<'lookup> {
    deployment: &'lookup Deployment,
    explicit_base: Option<&'lookup str>,
    settings: &'lookup Settings,
    environment: Environment<'lookup>,
    purpose: Purpose,
}

#[derive(Default)]
struct Resolved {
    base: Option<String>,
    key: Option<SecretString>,
}

impl From<KnownResolved> for Resolved {
    fn from(value: KnownResolved) -> Self {
        Self {
            base: value.api_base,
            key: value.api_key,
        }
    }
}

impl From<OtherResolved> for Resolved {
    fn from(value: OtherResolved) -> Self {
        Self {
            base: value.api_base,
            key: value.api_key,
        }
    }
}

#[derive(Clone, Copy)]
enum Host {
    Maritalk,
    Nadir,
    Ovhcloud,
    Embedding(ProviderId),
    Other(ProviderId),
}

fn host_of(provider: ProviderId, purpose: Purpose) -> Host {
    if provider == ProviderId::Maritalk {
        return Host::Maritalk;
    }
    if provider == ProviderId::Nadir {
        return Host::Nadir;
    }
    if provider == ProviderId::Ovhcloud {
        return Host::Ovhcloud;
    }
    if purpose == Purpose::Embedding
        && matches!(
            provider,
            ProviderId::Nebius | ProviderId::Wandb | ProviderId::Sambanova
        )
    {
        return Host::Embedding(provider);
    }
    Host::Other(provider)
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
    let lookup = Lookup {
        deployment,
        explicit_base: explicit_base.as_deref(),
        settings,
        environment: Environment(settings),
        purpose,
    };
    let resolved = host_resolution(host_of(provider, purpose), &lookup);
    let mut effective = deployment.clone();
    effective.api_key = resolved.key;
    if let Some(base) = resolved.base.filter(|value| !value.is_empty()) {
        effective.endpoint =
            Url::parse(&gpt_complete_url(Some(&base))).map_err(|error| OperationError::Encode {
                source: serde_json::Error::io(IoError::other(error)),
            })?;
        effective.api_base = base;
    } else {
        effective.api_base.clear();
    }
    Ok(effective)
}

fn host_resolution(host: Host, lookup: &Lookup<'_>) -> Resolved {
    match host {
        Host::Maritalk => Resolved {
            base: Some(base_of(lookup, "MARITALK_API_BASE", MARITALK_DEFAULT_BASE)),
            key: named_key(
                lookup,
                lookup.settings.maritalk_key.as_ref(),
                "MARITALK_API_KEY",
            ),
        },
        Host::Nadir => Resolved {
            base: Some(base_of(lookup, "NADIR_API_BASE", NADIR_DEFAULT_BASE)),
            key: lookup.deployment.api_key.clone(),
        },
        Host::Ovhcloud => Resolved {
            base: Some(base_of(lookup, "OVHCLOUD_API_BASE", OVHCLOUD_DEFAULT_BASE)),
            key: ovhcloud_key(lookup),
        },
        Host::Embedding(provider) => {
            let (default_base, base_variable, key_variable) = embedding_names(provider);
            Resolved {
                base: Some(base_of(lookup, base_variable, default_base)),
                key: named_key(
                    lookup,
                    lookup.settings.common.api_key.as_ref(),
                    key_variable,
                ),
            }
        }
        Host::Other(provider) => standard_resolution(provider, lookup),
    }
}

fn embedding_names(provider: ProviderId) -> (&'static str, &'static str, &'static str) {
    if provider == ProviderId::Nebius {
        return (NEBIUS_DEFAULT_BASE, "NEBIUS_API_BASE", "NEBIUS_API_KEY");
    }
    if provider == ProviderId::Wandb {
        return (WANDB_DEFAULT_BASE, "WANDB_API_BASE", "WANDB_API_KEY");
    }
    (
        SAMBANOVA_DEFAULT_BASE,
        "SAMBANOVA_API_BASE",
        "SAMBANOVA_API_KEY",
    )
}

fn standard_resolution(provider: ProviderId, lookup: &Lookup<'_>) -> Resolved {
    let model = lookup.deployment.model.clone();
    let api_base = lookup.explicit_base.map(str::to_owned);
    let api_key = lookup.deployment.api_key.clone();
    let outcome = if is_other_defaults(provider) {
        resolve_other(
            OtherRequest {
                provider,
                model,
                api_base,
                api_key,
            },
            &GlobalCredentials {
                api_key: lookup.settings.common.api_key.clone(),
                api_base: lookup.settings.common.api_base.clone(),
                xai_key: None,
                inception_key: None,
                lemonade_key: None,
            },
            &lookup.environment,
        )
        .ok()
        .map(Resolved::from)
    } else {
        resolve_provider_defaults(
            ProviderDefaultsRequest {
                provider: DefaultsProvider::Known(provider),
                model,
                api_base,
                api_key,
            },
            &lookup.environment,
            &JSONProviderRegistry::load(),
            &ProviderPolicies::default(),
        )
        .ok()
        .map(Resolved::from)
    };
    let mut resolved = outcome.unwrap_or_default();
    resolved.key = resolved.key.or_else(|| fallback_key(lookup.settings));
    resolved
}

fn fallback_key(settings: &Settings) -> Option<SecretString> {
    settings
        .common
        .api_key
        .clone()
        .or_else(|| settings.common.openai_key.clone())
        .or_else(|| settings.common.openai_api_key.clone())
}

const fn is_other_defaults(provider: ProviderId) -> bool {
    matches!(
        provider,
        ProviderId::Zai
            | ProviderId::Novita
            | ProviderId::Nscale
            | ProviderId::Moonshot
            | ProviderId::V0
            | ProviderId::Morph
            | ProviderId::Wandb
    )
}

fn base_of(lookup: &Lookup<'_>, variable: &str, default_base: &str) -> String {
    lookup
        .explicit_base
        .map(ToOwned::to_owned)
        .or_else(|| lookup.settings.common.api_base.clone())
        .or_else(|| EnvironmentLookup::lookup(&lookup.environment, variable))
        .unwrap_or_else(|| default_base.to_owned())
}

fn named_key(
    lookup: &Lookup<'_>,
    named: Option<&SecretString>,
    variable: &str,
) -> Option<SecretString> {
    lookup
        .deployment
        .api_key
        .clone()
        .or_else(|| named.cloned())
        .or_else(|| {
            EnvironmentLookup::lookup(&lookup.environment, variable).map(SecretString::from)
        })
        .or_else(|| lookup.settings.common.api_key.clone())
}

fn ovhcloud_key(lookup: &Lookup<'_>) -> Option<SecretString> {
    let named = match lookup.purpose {
        Purpose::Chat => lookup.settings.ovhcloud_key.as_ref(),
        Purpose::Embedding => lookup.settings.common.api_key.as_ref(),
    };
    named_key(lookup, named, "OVHCLOUD_API_KEY")
}
