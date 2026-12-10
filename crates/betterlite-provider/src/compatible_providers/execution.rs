use betterlite_config::sections::compatible_embedding_settings::{
    EmbeddingFamily, Globals as EmbeddingGlobals,
};
use betterlite_config::sections::compatible_provider_settings::{CompatibleIdentity, Settings};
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

pub(super) fn cometapi_embedding(
    embedding: &EmbeddingOperation,
    deployment: &Deployment,
) -> Result<PreparedRequest, OperationError> {
    let fallback = Settings::default();
    let settings = deployment
        .regional
        .as_deref()
        .map_or(&fallback, |runtime| &runtime.compatible);
    let input = convert(&embedding.request.input)?;
    let mut optional_params: Object = convert(&embedding.request)?;
    optional_params.shift_remove("model");
    optional_params.shift_remove("input");
    CometapiEmbedding {
        model: &embedding.model,
        input: &input,
        optional_params: &optional_params,
        api_base: (deployment.api_base != "https://api.openai.com/v1")
            .then_some(deployment.api_base.as_str()),
        api_key: deployment.api_key.as_ref(),
        timeout: deployment.timeout,
        globals: &EmbeddingGlobals {
            api_base: settings.api_base.clone(),
            api_key: settings.api_key.clone(),
            openai_like_key: settings.openai_like_key.clone(),
            cometapi_key: settings.cometapi_key.clone(),
        },
        settings: &settings.compatible_embedding,
    }
    .prepared()
    .map_err(|error| OperationError::Encode {
        source: serde_json::Error::io(IoError::other(error)),
    })
}

pub(super) fn effective_deployment(
    compatible: &Compatible,
    deployment: &Deployment,
) -> Result<Deployment, OperationError> {
    let fallback = Settings::default();
    let settings = deployment
        .regional
        .as_deref()
        .map_or(&fallback, |runtime| &runtime.compatible);
    let (api_base, api_key) = identity(compatible.provider, deployment, settings);
    let mut effective = deployment.clone();
    if let Some(base) = api_base {
        effective.api_base = base;
    }
    effective.api_key = api_key;
    effective.endpoint =
        Url::parse(&gpt_complete_url(Some(&effective.api_base))).map_err(BindingError::from)?;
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

fn identity(
    provider: ProviderId,
    deployment: &Deployment,
    settings: &Settings,
) -> (Option<String>, Option<SecretString>) {
    let base = (deployment.api_base != "https://api.openai.com/v1")
        .then_some(deployment.api_base.as_str());
    let key = deployment.api_key.as_ref();
    let dispatchers = [
        (ProviderId::Cometapi, CompatibleIdentity::Cometapi),
        (ProviderId::Compactifai, CompatibleIdentity::Compactifai),
        (ProviderId::Gdc, CompatibleIdentity::Gdc),
        (ProviderId::Bytez, CompatibleIdentity::Bytez),
    ];
    if let Some((_, identity)) = dispatchers.iter().find(|(id, _)| *id == provider) {
        return settings.resolve_identity(*identity, base, key);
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
        return settings.resolve_json_provider(provider, base, key);
    }
    native_identity(provider, deployment, settings)
}

fn native_identity(
    provider: ProviderId,
    deployment: &Deployment,
    settings: &Settings,
) -> (Option<String>, Option<SecretString>) {
    let base = (deployment.api_base != "https://api.openai.com/v1")
        .then_some(deployment.api_base.as_str());
    let key = deployment.api_key.as_ref();
    if provider == ProviderId::Deepseek {
        let (resolved, credential) = settings.deepseek.resolve(base, key);
        return (Some(resolved), credential);
    }
    if provider == ProviderId::Datarobot || provider == ProviderId::Clarifai {
        let (resolved, credential) = if provider == ProviderId::Datarobot {
            settings.host_identity.resolve_datarobot(base, key)
        } else {
            settings.host_identity.resolve_clarifai(base, key)
        };
        return (Some(resolved), Some(credential));
    }
    if provider == ProviderId::Aiml || provider == ProviderId::FeatherlessAi {
        let (resolved, credential) = if provider == ProviderId::Aiml {
            aiml::chat_identity(&settings.hosted_chat, base, key)
        } else {
            featherless::chat_identity(&settings.hosted_chat, base, key)
        };
        return (Some(resolved), credential);
    }
    default_identity(provider, deployment, settings)
}

fn default_identity(
    provider: ProviderId,
    deployment: &Deployment,
    settings: &Settings,
) -> (Option<String>, Option<SecretString>) {
    let base = (deployment.api_base != "https://api.openai.com/v1")
        .then_some(deployment.api_base.as_str());
    let key = deployment.api_key.as_ref();
    if matches!(provider, ProviderId::Friendliai | ProviderId::Galadriel) {
        let request = OtherRequest {
            provider,
            model: deployment.model.clone(),
            api_base: base.map(str::to_owned),
            api_key: key.cloned(),
        };
        if let Ok(resolved) = resolve_other(
            request,
            &GlobalCredentials::default(),
            &Environment(settings),
        ) {
            return (
                resolved.api_base,
                resolved.api_key.or_else(|| settings.api_key.clone()),
            );
        }
    }
    table_identity(provider, deployment, settings)
}

fn table_identity(
    provider: ProviderId,
    deployment: &Deployment,
    settings: &Settings,
) -> (Option<String>, Option<SecretString>) {
    let base = (deployment.api_base != "https://api.openai.com/v1")
        .then_some(deployment.api_base.as_str());
    let key = deployment.api_key.as_ref();
    let request = ProviderDefaultsRequest {
        provider: DefaultsProvider::Known(provider),
        model: deployment.model.clone(),
        api_base: base.map(str::to_owned),
        api_key: key.cloned(),
    };
    let resolved = resolve_provider_defaults(
        request,
        &Environment(settings),
        &JSONProviderRegistry::load(),
        &ProviderPolicies::default(),
    )
    .ok();
    (
        resolved
            .as_ref()
            .and_then(|identity| identity.api_base.clone())
            .or_else(|| base.map(str::to_owned)),
        resolved
            .and_then(|identity| identity.api_key)
            .or_else(|| key.cloned())
            .or_else(|| settings.api_key.clone()),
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
