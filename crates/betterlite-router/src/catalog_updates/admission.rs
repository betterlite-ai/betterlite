use betterlite_config::loader::EnvironmentLookup;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::{
    ProviderIdentity, ResolutionContext, ResolutionRequest, resolve,
};

use crate::deployment_identity::error::InvalidDeployment;
use crate::deployment_identity::spec::DeploymentSpec;
use crate::prompt_dispatch::known_callbacks::KNOWN_CALLBACKS;

const ENVIRONMENT_PREFIX: &str = "os.environ/";

// _add_deployment's provider check: a prompt management model skips it, and every other model must resolve to a provider LiteLLM knows.
pub fn admit_provider(
    spec: &DeploymentSpec,
    context: &ResolutionContext<'_>,
) -> Result<(), InvalidDeployment> {
    let model = text_param(spec, "model").unwrap_or_default();
    if let Some((prefix, _)) = model.split_once('/')
        && KNOWN_CALLBACKS.contains(&prefix)
    {
        return Ok(());
    }
    let resolution = resolve(
        &ResolutionRequest {
            model,
            custom_llm_provider: text_param(spec, "custom_llm_provider"),
            api_base: text_param(spec, "api_base"),
            api_key: None,
        },
        context,
    )
    .map_err(|error| InvalidDeployment::ProviderUnresolved {
        message: format!("litellm.BadRequestError: {error}"),
    })?;
    let name = match &resolution.provider {
        ProviderIdentity::Known(_) => return Ok(()),
        ProviderIdentity::Anyscale => "anyscale",
        ProviderIdentity::Custom(name) => name.as_str(),
    };
    if context.registry.exists(name) || context.custom_providers.contains(name) {
        return Ok(());
    }
    Err(InvalidDeployment::Rejected {
        message: format!("Unsupported provider - {name}"),
    })
}

fn text_param<'params>(spec: &'params DeploymentSpec, key: &str) -> Option<&'params str> {
    match spec.litellm_params.get(key) {
        Some(Json::Text(text)) => Some(text.as_str()),
        _ => None,
    }
}

// _add_deployment's edits: a router-level rpm or tpm fills a missing one, and a data source os.environ/ reference becomes its value.
pub fn normalize(spec: &mut DeploymentSpec, environment: &dyn EnvironmentLookup) {
    for limit in ["rpm", "tpm"] {
        let unset = matches!(spec.litellm_params.get(limit), None | Some(Json::Null));
        let router_level = spec
            .extra
            .get(limit)
            .filter(|value| !matches!(value, Json::Null));
        if let (true, Some(value)) = (unset, router_level) {
            spec.litellm_params.insert(limit.to_owned(), value.clone());
        }
    }
    let Some(Json::List(sources)) = spec.litellm_params.get_mut("dataSources") else {
        return;
    };
    for source in sources {
        let Json::Object(fields) = source else {
            continue;
        };
        let Some(Json::Object(parameters)) = fields.get_mut("parameters") else {
            continue;
        };
        for key in ["endpoint", "key"] {
            if let Some(Json::Text(text)) = parameters.get_mut(key)
                && text.starts_with(ENVIRONMENT_PREFIX)
            {
                *text = environment
                    .lookup(&text.replace(ENVIRONMENT_PREFIX, ""))
                    .unwrap_or_default();
            }
        }
    }
}
