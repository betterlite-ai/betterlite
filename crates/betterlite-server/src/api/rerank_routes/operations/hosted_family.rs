use std::collections::BTreeMap;
use std::fmt::Display;

use betterlite_core::api::rerank_provider_plan::dispatch::{Params, SendRequest, value_failure};
use betterlite_error::dispatch::RawException;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_provider::api::rerank_contracts::{BaseRerankConfig, OptionalRerankParams};
use betterlite_provider::api::rerank_operations::choice::{HostedFamily, map_with};
use betterlite_provider::api::rerank_operations::hosted_configs::azure_ai::{
    AzureAiRerankConfig, azure_ai_rerank_config,
};
use betterlite_provider::api::rerank_operations::hosted_configs::fireworks_ai::{
    FireworksAiRerankConfig, fireworks_ai_rerank_config,
};
use betterlite_provider::model_hub_dispatch::credentials::Globals;
use betterlite_provider::model_hub_dispatch::rerank::{
    HuggingFaceRerankConfig, huggingface_rerank_config,
};
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use secrecy::{ExposeSecret as _, SecretString};

use super::ProxyOperations;

mod tests;

const HUGGINGFACE_KEY: &str = "HUGGINGFACE_API_KEY";
const HUGGINGFACE_BASES: [&str; 2] = ["HF_API_BASE", "HUGGINGFACE_API_BASE"];

// map_options reads no name, so each config maps its parameters over an environment that read none
pub(super) fn map_hosted_family(
    family: HostedFamily,
    params: OptionalRerankParams<'_>,
    model: &str,
    provider: &str,
) -> Result<Params, Box<RawException>> {
    match family {
        HostedFamily::AzureAi => map_with(&AzureAiRerankConfig::default(), params, model, provider),
        HostedFamily::FireworksAi => {
            map_with(&FireworksAiRerankConfig::default(), params, model, provider)
        }
        HostedFamily::HuggingFace => {
            let empty: BTreeMap<String, String> = BTreeMap::new();
            let unread = huggingface_rerank_config(None, None, &Globals::default(), &empty)
                .map_err(|error| Box::new(value_failure(&error.to_string(), model, provider)))?;
            map_with(&unread, params, model, provider)
        }
    }
}

// each config reads its own key names at the call, from what the dispatcher handed over
pub(super) async fn send_hosted(
    operations: &ProxyOperations<'_>,
    family: HostedFamily,
    request: SendRequest<'_>,
    logging: &mut LoggingState,
) -> Result<RerankResponse, Box<RawException>> {
    let server = operations.context.server;
    let secrets = &server.shared.live_secrets;
    match family {
        // validate_environment reads AZURE_AI_API_KEY only when the dispatcher handed no key at all
        HostedFamily::AzureAi => {
            let globals = &server.config.sections.azure_provider_globals.globals;
            let environment = operations.context.environment;
            let global_key = globals.azure_key.as_ref();
            let read = azure_ai_rerank_config(
                request.api_key,
                request.api_base,
                environment,
                global_key,
                secrets,
            )
            .await;
            send_read(operations, read, request, logging).await
        }
        // FireworksAIRerankConfig reads the four key names again when main.py's own chain handed it no key
        HostedFamily::FireworksAi => {
            let read = fireworks_ai_rerank_config(request.api_key, secrets).await;
            send_read(operations, read, request, logging).await
        }
        HostedFamily::HuggingFace => {
            let config = hugging_face_config(operations, &request).await?;
            operations.send_selected(&config, request, logging).await
        }
    }
}

// a failed read or a config the provider refuses raises inside rerank's try block the way a ValueError would
async fn send_read<Config, Failure>(
    operations: &ProxyOperations<'_>,
    read: Result<Config, Failure>,
    request: SendRequest<'_>,
    logging: &mut LoggingState,
) -> Result<RerankResponse, Box<RawException>>
where
    Config: BaseRerankConfig,
    Failure: Display,
{
    let config = read.map_err(|error| {
        Box::new(value_failure(
            &error.to_string(),
            request.model,
            request.provider,
        ))
    })?;
    operations.send_selected(&config, request, logging).await
}

async fn hugging_face_config(
    operations: &ProxyOperations<'_>,
    request: &SendRequest<'_>,
) -> Result<HuggingFaceRerankConfig, Box<RawException>> {
    let sections = &operations.context.server.config.sections;
    let globals = Globals::from_settings(&sections.model_hub_credentials.inner);
    let key = hugging_face_credentials(operations, request, &globals)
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
    huggingface_rerank_config(key.as_ref(), None, &globals, &bases).map_err(|error| {
        Box::new(value_failure(
            &error.to_string(),
            request.model,
            request.provider,
        ))
    })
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
