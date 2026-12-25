use super::embedding;
use super::support::parse_url;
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

use crate::operation::OperationError;
use crate::prepared::deployment::Deployment;
use crate::provider::credentials::Purpose;
use crate::regional_host_dispatch::compatible_gateway::gpt_complete_url;

const OPENAI_DEFAULT_BASE: &str = "https://api.openai.com/v1";

// a host whose own main.py arm reads PREFIX_API_KEY and PREFIX_API_BASE, and the public base it falls back to; Nadir's chat reads no key
#[derive(Debug, Clone, Copy)]
pub(super) struct Custom {
    pub(super) key: &'static str,
    pub(super) base: &'static str,
    pub(super) default_base: &'static str,
}

const MARITALK: Custom = Custom {
    key: "MARITALK_API_KEY",
    base: "MARITALK_API_BASE",
    default_base: "https://chat.maritaca.ai/api",
};
const NADIR: Custom = Custom {
    key: "NADIR_API_KEY",
    base: "NADIR_API_BASE",
    default_base: "https://api.getnadir.com/v1",
};
const OVHCLOUD: Custom = Custom {
    key: "OVHCLOUD_API_KEY",
    base: "OVHCLOUD_API_BASE",
    default_base: "https://oai.endpoints.kepler.ai.cloud.ovh.net/v1",
};
const NEBIUS: Custom = Custom {
    key: "NEBIUS_API_KEY",
    base: "NEBIUS_API_BASE",
    default_base: "api.studio.nebius.ai/v1",
};
const WANDB: Custom = Custom {
    key: "WANDB_API_KEY",
    base: "WANDB_API_BASE",
    default_base: "https://api.inference.wandb.ai/v1",
};
const SAMBANOVA: Custom = Custom {
    key: "SAMBANOVA_API_KEY",
    base: "SAMBANOVA_API_BASE",
    default_base: "https://api.sambanova.ai/v1",
};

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
    let mut effective = deployment.clone();
    if let Some(custom) = custom_defaults(provider, purpose) {
        // A live base can equal the OpenAI placeholder, so only an unstaged call applies the placeholder rule.
        if deployment.regional.is_none() {
            unstaged_base(&mut effective, custom)?;
        }
        return Ok(effective);
    }
    let (resolved_base, resolved_key) =
        standard_resolution(provider, deployment, settings, explicit_base(deployment));
    effective.api_key = resolved_key;
    if let Some(base) = resolved_base.filter(|value| !value.is_empty()) {
        effective.endpoint = parse_url(&gpt_complete_url(Some(&base)))?;
        effective.api_base = base;
    } else {
        effective.api_base.clear();
    }
    Ok(effective)
}

pub(super) fn unstaged_base(
    deployment: &mut Deployment,
    custom: Custom,
) -> Result<(), OperationError> {
    let common = deployment
        .regional
        .as_deref()
        .and_then(|runtime| runtime.compatible_m_z.common.api_base.as_deref());
    let base = explicit_base(deployment)
        .or(common)
        .filter(|value| !value.is_empty())
        .unwrap_or(custom.default_base)
        .to_owned();
    deployment.endpoint = parse_url(&gpt_complete_url(Some(&base)))?;
    deployment.api_base = base;
    Ok(())
}

pub(super) fn custom_defaults(provider: ProviderId, purpose: Purpose) -> Option<Custom> {
    // Maritalk and Nadir have no embedding arm in main.py, so their bindings keep get_llm_provider's credentials.
    if purpose == Purpose::Embedding && !embedding::handles(provider) {
        return None;
    }
    if provider == ProviderId::Maritalk {
        return Some(MARITALK);
    }
    if provider == ProviderId::Nadir {
        return Some(NADIR);
    }
    if provider == ProviderId::Ovhcloud {
        return Some(OVHCLOUD);
    }
    if purpose == Purpose::Chat {
        return None;
    }
    if provider == ProviderId::Nebius {
        return Some(NEBIUS);
    }
    if provider == ProviderId::Wandb {
        return Some(WANDB);
    }
    (provider == ProviderId::Sambanova).then_some(SAMBANOVA)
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

pub(super) fn explicit_base(deployment: &Deployment) -> Option<&str> {
    Some(deployment.api_base.as_str())
        .filter(|base| !base.is_empty() && *base != OPENAI_DEFAULT_BASE)
}
