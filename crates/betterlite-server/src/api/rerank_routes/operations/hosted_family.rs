use std::collections::BTreeMap;

use betterlite_core::api::rerank_provider_plan::dispatch::{Params, SendRequest, value_failure};
use betterlite_error::dispatch::RawException;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_openai::fireworks_ai_common::FireworksEnv;
use betterlite_provider::api::rerank_contracts::OptionalRerankParams;
use betterlite_provider::api::rerank_operations::choice::map_with;
use betterlite_provider::api::rerank_operations::hosted_configs::azure_ai::{
    AzureAiRerankConfig, azure_ai_rerank_config,
};
use betterlite_provider::api::rerank_operations::hosted_configs::fireworks_ai::{
    FireworksAiRerankConfig, fireworks_ai_rerank_config,
};
use betterlite_provider::model_hub_dispatch::credentials::Globals;
use betterlite_provider::model_hub_dispatch::rerank::huggingface_rerank_config;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use secrecy::{ExposeSecret as _, SecretString};

use super::ProxyOperations;

mod tests;

const HUGGINGFACE_KEY: &str = "HUGGINGFACE_API_KEY";
const HUGGINGFACE_BASES: [&str; 2] = ["HF_API_BASE", "HUGGINGFACE_API_BASE"];

// map_options reads no name, so each config maps its parameters over an environment that read none
pub(super) fn map_azure_ai(
    params: OptionalRerankParams<'_>,
    model: &str,
    provider: &str,
) -> Result<Params, Box<RawException>> {
    let unread = AzureAiRerankConfig {
        environment_key: None,
        global_key: None,
        environment: BTreeMap::new(),
        api_base: None,
    };
    map_with(&unread, params, model, provider)
}

pub(super) fn map_fireworks_ai(
    params: OptionalRerankParams<'_>,
    model: &str,
    provider: &str,
) -> Result<Params, Box<RawException>> {
    let unread = FireworksAiRerankConfig {
        env: FireworksEnv::default(),
    };
    map_with(&unread, params, model, provider)
}

pub(super) fn map_hugging_face(
    params: OptionalRerankParams<'_>,
    model: &str,
    provider: &str,
) -> Result<Params, Box<RawException>> {
    let empty: BTreeMap<String, String> = BTreeMap::new();
    let unread = huggingface_rerank_config(None, None, &Globals::default(), &empty)
        .map_err(|error| Box::new(value_failure(&error.to_string(), model, provider)))?;
    map_with(&unread, params, model, provider)
}

// validate_environment reads AZURE_AI_API_KEY only when the dispatcher handed no key at all
pub(super) async fn send_azure_ai(
    operations: &ProxyOperations<'_>,
    request: SendRequest<'_>,
    logging: &mut LoggingState,
) -> Result<RerankResponse, Box<RawException>> {
    let server = operations.context.server;
    let config = azure_ai_rerank_config(
        request.api_key,
        request.api_base,
        operations.context.environment,
        server
            .config
            .sections
            .azure_provider_globals
            .globals
            .azure_key
            .as_ref(),
        &server.shared.live_secrets,
    )
    .await
    .map_err(|error| {
        Box::new(value_failure(
            &error.to_string(),
            request.model,
            request.provider,
        ))
    })?;
    operations.send_selected(&config, request, logging).await
}

// FireworksAIRerankConfig reads the four key names again when main.py's own chain handed it no key
pub(super) async fn send_fireworks_ai(
    operations: &ProxyOperations<'_>,
    request: SendRequest<'_>,
    logging: &mut LoggingState,
) -> Result<RerankResponse, Box<RawException>> {
    let secrets = &operations.context.server.shared.live_secrets;
    let config = fireworks_ai_rerank_config(request.api_key, secrets)
        .await
        .map_err(|error| {
            Box::new(value_failure(
                &error.to_string(),
                request.model,
                request.provider,
            ))
        })?;
    operations.send_selected(&config, request, logging).await
}

pub(super) async fn send_hugging_face(
    operations: &ProxyOperations<'_>,
    request: SendRequest<'_>,
    logging: &mut LoggingState,
) -> Result<RerankResponse, Box<RawException>> {
    let sections = &operations.context.server.config.sections;
    let globals = Globals::from_settings(&sections.model_hub_credentials.inner);
    let key = hugging_face_credentials(operations, &request, &globals)
        .await
        .map_err(|error| {
            Box::new(value_failure(
                &error.to_string(),
                request.model,
                request.provider,
            ))
        })?;
    // get_complete_url reads these two from os.environ; the key never comes from the startup map
    let environment = operations.context.environment;
    let bases: BTreeMap<String, String> = HUGGINGFACE_BASES
        .iter()
        .filter_map(|name| {
            let value = environment.get(*name)?;
            Some(((*name).to_owned(), value.clone()))
        })
        .collect();
    let config =
        huggingface_rerank_config(key.as_ref(), None, &globals, &bases).map_err(|error| {
            Box::new(value_failure(
                &error.to_string(),
                request.model,
                request.provider,
            ))
        })?;
    operations.send_selected(&config, request, logging).await
}

// get_api_credentials: `api_key or litellm.huggingface_key or HUGGINGFACE_API_KEY`, then a base chain it computes and drops
async fn hugging_face_credentials(
    operations: &ProxyOperations<'_>,
    request: &SendRequest<'_>,
    globals: &Globals<'_>,
) -> Result<Option<SecretString>, SecretLookupError> {
    let secrets = &operations.context.server.shared.live_secrets;
    let call = request
        .api_key
        .filter(|key| !key.expose_secret().is_empty());
    let global = globals
        .huggingface_key
        .filter(|key| !key.expose_secret().is_empty());
    let key = if call.is_some() || global.is_some() {
        call.cloned()
    } else {
        secrets.secret_str(HUGGINGFACE_KEY).await?
    };
    let settings = &operations
        .context
        .server
        .config
        .sections
        .embedding_provider_settings;
    if settings.api_base.as_deref().is_none_or(str::is_empty) {
        secrets.first_str(&HUGGINGFACE_BASES).await?;
    }
    Ok(key)
}
