use std::io::Error as IoError;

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
const MARITALK_DEFAULT_BASE: &str = "https://chat.maritaca.ai/api";
const NADIR_DEFAULT_BASE: &str = "https://api.getnadir.com/v1";
const OVHCLOUD_DEFAULT_BASE: &str = "https://oai.endpoints.kepler.ai.cloud.ovh.net/v1";
const NEBIUS_DEFAULT_BASE: &str = "api.studio.nebius.ai/v1";
const WANDB_DEFAULT_BASE: &str = "https://api.inference.wandb.ai/v1";
const SAMBANOVA_DEFAULT_BASE: &str = "https://api.sambanova.ai/v1";

// The OVHCloud chat dispatcher reads litellm.ovhcloud_key while its embedding branch does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Purpose {
    Chat,
    Embedding,
}

struct Environment<'settings>(&'settings Settings);

impl DefaultsEnvironment for Environment<'_> {
    fn lookup(&self, name: &str) -> Option<String> {
        self.0
            .environment
            .get(name)
            .map(|value| value.expose_secret().to_owned())
    }
}

impl OtherDefaultsEnvironment for Environment<'_> {
    fn lookup(&self, name: &str) -> Option<String> {
        DefaultsEnvironment::lookup(self, name)
    }
}

type Credentials = (Option<String>, Option<SecretString>);

pub(super) fn effective_deployment(
    provider: ProviderId,
    deployment: &Deployment,
    settings: &Settings,
    purpose: Purpose,
) -> Result<Deployment, OperationError> {
    let explicit = Some(deployment.api_base.as_str())
        .filter(|base| !base.is_empty() && *base != OPENAI_DEFAULT_BASE);
    let mut effective = deployment.clone();
    let (resolved_base, resolved_key) =
        if let Some((prefix, default_base)) = custom_defaults(provider, purpose) {
            let base = explicit
                .or(settings.common.api_base.as_deref())
                .or_else(|| {
                    settings
                        .environment
                        .get(&format!("{prefix}_API_BASE"))
                        .map(SecretString::expose_secret)
                })
                .unwrap_or(default_base);
            let key = deployment
                .api_key
                .clone()
                .or_else(|| custom_key(settings, provider, prefix, purpose));
            (Some(base.to_owned()), key)
        } else {
            standard_resolution(provider, deployment, settings, explicit)
        };
    effective.api_key = resolved_key;
    if let Some(base) = resolved_base.filter(|value| !value.is_empty()) {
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

fn custom_defaults(provider: ProviderId, purpose: Purpose) -> Option<(&'static str, &'static str)> {
    if provider == ProviderId::Maritalk {
        return Some(("MARITALK", MARITALK_DEFAULT_BASE));
    }
    if provider == ProviderId::Nadir {
        return Some(("NADIR", NADIR_DEFAULT_BASE));
    }
    if provider == ProviderId::Ovhcloud {
        return Some(("OVHCLOUD", OVHCLOUD_DEFAULT_BASE));
    }
    if purpose == Purpose::Chat {
        return None;
    }
    if provider == ProviderId::Nebius {
        return Some(("NEBIUS", NEBIUS_DEFAULT_BASE));
    }
    if provider == ProviderId::Wandb {
        return Some(("WANDB", WANDB_DEFAULT_BASE));
    }
    (provider == ProviderId::Sambanova).then_some(("SAMBANOVA", SAMBANOVA_DEFAULT_BASE))
}

fn custom_key(
    settings: &Settings,
    provider: ProviderId,
    prefix: &str,
    purpose: Purpose,
) -> Option<SecretString> {
    let environment = settings.environment.get(&format!("{prefix}_API_KEY"));
    let shared = settings.common.api_key.as_ref();
    match purpose {
        Purpose::Embedding => shared.or(environment),
        Purpose::Chat if provider == ProviderId::Maritalk => {
            settings.maritalk_key.as_ref().or(environment).or(shared)
        }
        Purpose::Chat if provider == ProviderId::Ovhcloud => {
            settings.ovhcloud_key.as_ref().or(environment).or(shared)
        }
        Purpose::Chat => None,
    }
    .cloned()
}

fn standard_resolution(
    provider: ProviderId,
    deployment: &Deployment,
    settings: &Settings,
    explicit: Option<&str>,
) -> Credentials {
    let model = deployment.model.clone();
    let api_base = explicit.map(str::to_owned);
    let api_key = deployment.api_key.clone();
    let environment = Environment(settings);
    let outcome = if is_other_defaults(provider) {
        resolve_other(
            OtherRequest {
                provider,
                model,
                api_base,
                api_key,
            },
            &GlobalCredentials {
                api_key: settings.common.api_key.clone(),
                api_base: settings.common.api_base.clone(),
                xai_key: None,
                inception_key: None,
                lemonade_key: None,
            },
            &environment,
        )
        .ok()
        .map(|value| (value.api_base, value.api_key))
    } else {
        resolve_provider_defaults(
            ProviderDefaultsRequest {
                provider: DefaultsProvider::Known(provider),
                model,
                api_base,
                api_key,
            },
            &environment,
            &JSONProviderRegistry::load(),
            &ProviderPolicies::default(),
        )
        .ok()
        .map(|value| (value.api_base, value.api_key))
    };
    let (base, key) = outcome.unwrap_or_default();
    (base, key.or_else(|| fallback_key(settings)))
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
