use betterlite_config::sections::compatible_embedding_settings::{
    EmbeddingFamily, Globals as EmbeddingGlobals,
};
use betterlite_config::sections::compatible_provider_settings::{
    DEFAULT_COMETAPI_API_BASE, DEFAULT_COMPACTIFAI_API_BASE, Settings,
};
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::{
    environment::EnvironmentLookup,
    model::{DefaultsProvider, ProviderDefaultsRequest},
    policies::ProviderPolicies,
    resolve::resolve_provider_defaults,
};
use betterlite_models::provider_defaults_b::{
    environment::EnvironmentLookup as OtherEnvironment, globals::GlobalCredentials,
    model::ProviderDefaultsRequest as OtherRequest,
    resolve::resolve_provider_defaults as resolve_other,
};
use betterlite_openai::agent_and_diffusion_hosts::AgentHost;
use betterlite_openai::hosted_chat_options::{aiml, featherless};
use betterlite_prompts::arguments::json::Object;
use secrecy::{ExposeSecret as _, SecretString};
use url::Url;

use super::Compatible;
use super::error::BindingError;
use crate::compatible_embedding_call::CometapiEmbedding;
use crate::operation::{EmbeddingOperation, OperationError};
use crate::prepared::PreparedRequest;
use crate::prepared::body::convert;
use crate::prepared::deployment::Deployment;
use crate::regional_host_dispatch::compatible_gateway::gpt_complete_url;
use std::io::Error as IoError;

// a deployment with no configured base holds this one, and the compatible hosts treat it as unset
pub(super) const DEFAULT_OPENAI_BASE: &str = "https://api.openai.com/v1";

// the four hosts whose provider variables the credential stage reads, each with the public base an empty one takes
const DISPATCHERS: [(ProviderId, Option<&str>); 4] = [
    (ProviderId::Cometapi, Some(DEFAULT_COMETAPI_API_BASE)),
    (ProviderId::Compactifai, Some(DEFAULT_COMPACTIFAI_API_BASE)),
    (ProviderId::Gdc, None),
    (ProviderId::Bytez, None),
];

pub(super) fn cometapi_embedding(
    embedding: &EmbeddingOperation,
    deployment: &Deployment,
) -> Result<PreparedRequest, OperationError> {
    let input = convert(&embedding.request.input)?;
    let mut optional_params: Object = convert(&embedding.request)?;
    optional_params.shift_remove("model");
    optional_params.shift_remove("input");
    CometapiEmbedding {
        model: &embedding.model,
        input: &input,
        optional_params: &optional_params,
        api_base: Some(deployment.api_base.as_str()),
        api_key: deployment.api_key.as_ref(),
        timeout: deployment.timeout,
    }
    .prepared()
    .map_err(|error| OperationError::Encode {
        source: serde_json::Error::io(IoError::other(error)),
    })
}

pub(super) fn effective_deployment(
    compatible: Compatible,
    deployment: &Deployment,
) -> Result<Deployment, OperationError> {
    let fallback = Settings::default();
    let settings = deployment
        .regional
        .as_deref()
        .map_or(&fallback, |runtime| &runtime.compatible);
    let request = OtherRequest {
        provider: compatible.provider,
        model: deployment.model.clone(),
        api_base: (deployment.api_base != DEFAULT_OPENAI_BASE)
            .then(|| deployment.api_base.clone())
            .filter(|base| !base.is_empty()),
        api_key: deployment.api_key.clone(),
    };
    let (api_base, api_key) = identity(request, settings);
    let mut effective = deployment.clone();
    if let Some(base) = api_base.filter(|value| !value.is_empty()) {
        effective.endpoint =
            Url::parse(&gpt_complete_url(Some(&base))).map_err(BindingError::from)?;
        effective.api_base = base;
    } else {
        effective.api_base.clear();
    }
    effective.api_key = api_key;
    Ok(effective)
}

pub(super) fn agent(provider: ProviderId) -> Option<AgentHost> {
    [
        (ProviderId::GradientAi, AgentHost::Gradient),
        (ProviderId::Heroku, AgentHost::Heroku),
        (ProviderId::Hyperbolic, AgentHost::Hyperbolic),
        (ProviderId::LambdaAi, AgentHost::LambdaAi),
        (ProviderId::Inception, AgentHost::Inception),
    ]
    .into_iter()
    .find_map(|(id, host)| (id == provider).then_some(host))
}

fn identity(request: OtherRequest, settings: &Settings) -> (Option<String>, Option<SecretString>) {
    let provider = request.provider;
    let base = request.api_base.as_deref();
    let key = request.api_key.as_ref();
    if let Some((_, public_base)) = DISPATCHERS.iter().find(|(id, _)| *id == provider) {
        let api_key = key.filter(|secret| !secret.expose_secret().is_empty());
        return (base.or(*public_base).map(str::to_owned), api_key.cloned());
    }
    if let Some(host) = agent(provider) {
        let preferred = if host == AgentHost::Gradient {
            settings.api_base.as_deref().or(base)
        } else {
            base
        };
        return host.provider_info(&settings.agent_hosts, preferred, key);
    }
    if provider == ProviderId::OpenaiLike {
        let resolved = settings.compatible_embedding.identity(
            EmbeddingFamily::OpenAiLike,
            &EmbeddingGlobals {
                api_base: settings.api_base.clone(),
                api_key: settings.api_key.clone(),
                openai_like_key: settings.openai_like_key.clone(),
                cometapi_key: settings.cometapi_key.clone(),
            },
            base,
            key,
        );
        return (resolved.api_base, resolved.api_key);
    }
    let registry = JSONProviderRegistry::load();
    if registry.exists(&provider.to_string()) {
        let resolved = settings.resolve_json_provider(provider, base, key);
        return (resolved.api_base, resolved.api_key);
    }
    native_identity(provider, base, key, settings).map_or_else(
        || default_identity(request, settings),
        |(resolved_base, resolved_key)| (Some(resolved_base), resolved_key),
    )
}

fn native_identity(
    provider: ProviderId,
    base: Option<&str>,
    key: Option<&SecretString>,
    settings: &Settings,
) -> Option<(String, Option<SecretString>)> {
    let resolved = if provider == ProviderId::Deepseek {
        settings.deepseek.resolve(base, key)
    } else if provider == ProviderId::Datarobot {
        let (url, credential) = settings.host_identity.resolve_datarobot(base, key);
        (url, Some(credential))
    } else if provider == ProviderId::Clarifai {
        let (url, credential) = settings.host_identity.resolve_clarifai(base, key);
        (url, Some(credential))
    } else if provider == ProviderId::Aiml {
        aiml::chat_identity(&settings.hosted_chat, base, key)
    } else if provider == ProviderId::FeatherlessAi {
        featherless::chat_identity(&settings.hosted_chat, base, key)
    } else {
        return None;
    };
    Some(resolved)
}

fn default_identity(
    request: OtherRequest,
    settings: &Settings,
) -> (Option<String>, Option<SecretString>) {
    if matches!(
        request.provider,
        ProviderId::Friendliai | ProviderId::Galadriel
    ) && let Ok(resolved) = resolve_other(
        request.clone(),
        &GlobalCredentials::default(),
        &Environment(settings),
    ) {
        return (
            resolved.api_base,
            resolved.api_key.or_else(|| settings.api_key.clone()),
        );
    }
    let defaults = ProviderDefaultsRequest {
        provider: DefaultsProvider::Known(request.provider),
        model: request.model,
        api_base: request.api_base.clone(),
        api_key: request.api_key.clone(),
    };
    let resolved = resolve_provider_defaults(
        defaults,
        &Environment(settings),
        &JSONProviderRegistry::load(),
        &ProviderPolicies::default(),
    )
    .ok();
    let (base, key) = resolved.map_or((None, None), |value| (value.api_base, value.api_key));
    (
        base.or(request.api_base),
        key.or(request.api_key).or_else(|| settings.api_key.clone()),
    )
}

struct Environment<'settings>(&'settings Settings);
impl EnvironmentLookup for Environment<'_> {
    fn lookup(&self, name: &str) -> Option<String> {
        self.0
            .provider_environment
            .get(name)
            .map(|value| value.expose_secret().to_owned())
    }
}

impl OtherEnvironment for Environment<'_> {
    fn lookup(&self, name: &str) -> Option<String> {
        EnvironmentLookup::lookup(self, name)
    }
}
