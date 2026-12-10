use betterlite_config::sections::compatible_embedding_settings::{
    EmbeddingFamily, Globals as EmbeddingGlobals,
};
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_prompts::arguments::json::{Json as PromptJson, Object};
use secrecy::SecretString;
use url::Url;

use crate::operation::{EmbeddingOperation, OperationError};
use crate::prepared::PreparedRequest;
use crate::prepared::deployment::Deployment;

use super::Compatible;

pub(super) fn cometapi_embedding(
    embedding: &EmbeddingOperation,
    deployment: &Deployment,
) -> Result<PreparedRequest, OperationError> {
    let runtime = deployment
        .regional
        .as_deref()
        .ok_or_else(|| super::unsupported(ProviderId::Cometapi, "embedding runtime"))?;
    let input_value = serde_json::to_value(&embedding.request.input)
        .map_err(|source| OperationError::Encode { source })?;
    let input: PromptJson =
        serde_json::from_value(input_value).map_err(|source| OperationError::Encode { source })?;
    let options_value = serde_json::to_value(&embedding.request)
        .map_err(|source| OperationError::Encode { source })?;
    let mut optional_params: Object = serde_json::from_value(options_value)
        .map_err(|source| OperationError::Encode { source })?;
    optional_params.shift_remove("model");
    optional_params.shift_remove("input");
    crate::compatible_embedding_call::CometapiEmbedding {
        model: &embedding.model,
        input: &input,
        optional_params: &optional_params,
        api_base: supplied_base(deployment),
        api_key: deployment.api_key.as_ref(),
        timeout: deployment.timeout,
        globals: &compatible_globals(&runtime.compatible),
        settings: &runtime.compatible.compatible_embedding,
    }
    .prepared()
    .map_err(|error| OperationError::Encode {
        source: serde_json::Error::io(std::io::Error::other(error)),
    })
}

pub(super) fn effective_deployment(
    compatible: &Compatible,
    deployment: &Deployment,
) -> Result<Deployment, OperationError> {
    let Some(runtime) = deployment.regional.as_deref() else {
        return Ok(deployment.clone());
    };
    match compatible.provider {
            ProviderId::OpenaiLike => openai_like_deployment(deployment, &runtime.compatible),
            ProviderId::Deepseek => deepseek_deployment(deployment, &runtime.compatible),
            ProviderId::Cometapi => identity_deployment(
                deployment,
                runtime.compatible.resolve_identity(
                    betterlite_config::sections::compatible_provider_settings::CompatibleIdentity::Cometapi,
                    supplied_base(deployment),
                    deployment.api_key.as_ref(),
                ),
            ),
            ProviderId::Compactifai => identity_deployment(
                deployment,
                runtime.compatible.resolve_identity(
                    betterlite_config::sections::compatible_provider_settings::CompatibleIdentity::Compactifai,
                    supplied_base(deployment),
                    deployment.api_key.as_ref(),
                ),
            ),
            ProviderId::Datarobot => datarobot_deployment(deployment, &runtime.compatible),
            ProviderId::GradientAi => gradient_deployment(deployment, &runtime.compatible),
            ProviderId::Gdc => identity_deployment(
                deployment,
                runtime.compatible.resolve_identity(
                    betterlite_config::sections::compatible_provider_settings::CompatibleIdentity::Gdc,
                    supplied_base(deployment),
                    deployment.api_key.as_ref(),
                ),
            ),
            ProviderId::Bytez => identity_deployment(
                deployment,
                runtime.compatible.resolve_identity(
                    betterlite_config::sections::compatible_provider_settings::CompatibleIdentity::Bytez,
                    supplied_base(deployment),
                    deployment.api_key.as_ref(),
                ),
            ),
            ProviderId::Heroku => heroku_deployment(deployment, &runtime.compatible),
            ProviderId::TextCompletionInception | ProviderId::Inception => {
                inception_deployment(deployment, &runtime.compatible)
            }
        _ => json_provider_deployment(deployment, compatible.provider, &runtime.compatible),
    }
}

fn openai_like_deployment(
    deployment: &Deployment,
    settings: &betterlite_config::sections::compatible_provider_settings::Settings,
) -> Result<Deployment, OperationError> {
    let identity = settings.compatible_embedding.identity(
        EmbeddingFamily::OpenAiLike,
        &compatible_globals(settings),
        supplied_base(deployment),
        deployment.api_key.as_ref(),
    );
    let mut effective = deployment.clone();
    effective.api_base = identity.api_base.unwrap_or(deployment.api_base.clone());
    effective.api_key = identity
        .api_key
        .or_else(|| Some(SecretString::from(String::new())));
    effective.endpoint = chat_endpoint(&effective.api_base)?;
    Ok(effective)
}

fn deepseek_deployment(
    deployment: &Deployment,
    settings: &betterlite_config::sections::compatible_provider_settings::Settings,
) -> Result<Deployment, OperationError> {
    let (api_base, api_key) = settings
        .deepseek
        .resolve(supplied_base(deployment), deployment.api_key.as_ref());
    identity_deployment(deployment, (Some(api_base), api_key))
}

fn datarobot_deployment(
    deployment: &Deployment,
    settings: &betterlite_config::sections::compatible_provider_settings::Settings,
) -> Result<Deployment, OperationError> {
    let (api_base, api_key) = settings
        .host_identity
        .resolve_datarobot(supplied_base(deployment), deployment.api_key.as_ref());
    identity_deployment(deployment, (Some(api_base), Some(api_key)))
}

fn gradient_deployment(
    deployment: &Deployment,
    settings: &betterlite_config::sections::compatible_provider_settings::Settings,
) -> Result<Deployment, OperationError> {
    let api_base = settings
        .api_base
        .clone()
        .or_else(|| settings.agent_hosts.gradient_ai_agent_endpoint.clone())
        .unwrap_or_else(|| deployment.api_base.clone());
    let api_key = deployment
        .api_key
        .clone()
        .or_else(|| settings.agent_hosts.gradient_ai_api_key.clone());
    identity_deployment(deployment, (Some(api_base), api_key))
}

fn heroku_deployment(
    deployment: &Deployment,
    settings: &betterlite_config::sections::compatible_provider_settings::Settings,
) -> Result<Deployment, OperationError> {
    let api_base = first_nonempty([
        supplied_base(deployment),
        settings.agent_hosts.heroku_api_base.as_deref(),
        None,
    ]);
    let api_key = deployment
        .api_key
        .clone()
        .or_else(|| settings.agent_hosts.heroku_api_key.clone());
    identity_deployment(deployment, (api_base, api_key))
}

fn inception_deployment(
    deployment: &Deployment,
    settings: &betterlite_config::sections::compatible_provider_settings::Settings,
) -> Result<Deployment, OperationError> {
    let api_base = first_nonempty([
        supplied_base(deployment),
        settings.agent_hosts.inception_api_base.as_deref(),
        None,
    ]);
    let api_key = deployment
        .api_key
        .clone()
        .or_else(|| settings.agent_hosts.inception_key.clone())
        .or_else(|| settings.agent_hosts.inception_api_key.clone());
    identity_deployment(deployment, (api_base, api_key))
}

fn identity_deployment(
    deployment: &Deployment,
    identity: (Option<String>, Option<SecretString>),
) -> Result<Deployment, OperationError> {
    let mut effective = deployment.clone();
    if let Some(api_base) = identity.0 {
        effective.api_base = api_base;
    }
    effective.api_key = identity.1;
    effective.endpoint = chat_endpoint(&effective.api_base)?;
    Ok(effective)
}

fn first_nonempty(values: [Option<&str>; 3]) -> Option<String> {
    values
        .into_iter()
        .flatten()
        .find(|value| !value.is_empty())
        .map(str::to_owned)
}

fn supplied_base(deployment: &Deployment) -> Option<&str> {
    (deployment.api_base != "https://api.openai.com/v1").then_some(deployment.api_base.as_str())
}

fn json_provider_deployment(
    deployment: &Deployment,
    provider: ProviderId,
    settings: &betterlite_config::sections::compatible_provider_settings::Settings,
) -> Result<Deployment, OperationError> {
    let registry = JSONProviderRegistry::load();
    if betterlite_core::compatible_providers::json_descriptor(&registry, provider).is_none() {
        return Ok(deployment.clone());
    }
    let (api_base, api_key) = settings.resolve_json_provider(
        provider,
        supplied_base(deployment),
        deployment.api_key.as_ref(),
    );
    let mut effective = deployment.clone();
    if let Some(api_base) = api_base {
        effective.api_base = api_base;
    }
    effective.api_key = api_key;
    effective.endpoint = chat_endpoint(&effective.api_base)?;
    Ok(effective)
}

fn compatible_globals(
    settings: &betterlite_config::sections::compatible_provider_settings::Settings,
) -> EmbeddingGlobals {
    EmbeddingGlobals {
        api_base: settings.api_base.clone(),
        api_key: settings.api_key.clone(),
        openai_like_key: settings.openai_like_key.clone(),
        cometapi_key: settings.cometapi_key.clone(),
    }
}

fn chat_endpoint(base: &str) -> Result<Url, OperationError> {
    let mut endpoint = Url::parse(base).map_err(|source| OperationError::Encode {
        source: serde_json::Error::io(std::io::Error::other(source)),
    })?;
    let path = format!("{}/chat/completions", endpoint.path().trim_end_matches('/'));
    endpoint.set_path(&path);
    Ok(endpoint)
}
