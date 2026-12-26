use std::collections::BTreeMap;

use betterlite_core::api::rerank_provider_plan::dispatch::{Params, SendRequest, value_failure};
use betterlite_error::dispatch::RawException;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_provider::api::rerank_contracts::OptionalRerankParams;
use betterlite_provider::api::rerank_operations::choice::map_with;
use betterlite_provider::api::rerank_operations::hosted_configs::{AzureAi, Entra, HostedConfig};
use betterlite_provider::model_hub_dispatch::credentials::Globals;
use betterlite_provider::model_hub_dispatch::rerank::huggingface_rerank_config;
use secrecy::ExposeSecret as _;

use super::ProxyOperations;

mod sources;
mod tests;

pub(super) fn map_hub(
    params: OptionalRerankParams<'_>,
    model: &str,
    provider: &str,
) -> Result<Params, Box<RawException>> {
    let config = huggingface_rerank_config(None, None, &Globals::default(), &BTreeMap::new())
        .map_err(|error| Box::new(value_failure(&error.to_string(), model, provider)))?;
    map_with(&config, params, model, provider)
}

pub(super) async fn send_hub(
    operations: &ProxyOperations<'_>,
    mut request: SendRequest<'_>,
    logging: &mut LoggingState,
) -> Result<RerankResponse, Box<RawException>> {
    let server = operations.context.server;
    let secrets = &server.shared.live_secrets;
    let sections = &server.config.sections;
    let globals = Globals::from_settings(&sections.model_hub_credentials.inner);
    let fail = |message: &str| Box::new(value_failure(message, request.model, request.provider));
    request.api_key = request
        .api_key
        .filter(|key| !key.expose_secret().is_empty());
    let fallback = globals
        .huggingface_key
        .filter(|key| !key.expose_secret().is_empty());
    let key = match request.api_key.or(fallback) {
        Some(key) => Some(key.clone()),
        None => secrets
            .secret_str("HUGGINGFACE_API_KEY")
            .await
            .map_err(|error| fail(&error.to_string()))?,
    };
    let base = match request.api_base {
        Some(base) => Some(base.to_owned()),
        None => secrets
            .first_str(&["HF_API_BASE", "HUGGINGFACE_API_BASE"])
            .await
            .map_err(|error| fail(&error.to_string()))?
            .map(|base| base.expose_secret().to_owned()),
    };
    let config = huggingface_rerank_config(
        key.as_ref(),
        base.as_deref(),
        &Globals::default(),
        &BTreeMap::new(),
    )
    .map_err(|error| fail(&error.to_string()))?;
    operations.send_selected(&config, request, logging).await
}

pub(super) async fn send_azure(
    operations: &ProxyOperations<'_>,
    request: SendRequest<'_>,
    logging: &mut LoggingState,
) -> Result<RerankResponse, Box<RawException>> {
    let server = operations.context.server;
    let sections = &server.config.sections;
    let environment = operations.context.environment;
    let sources = sources::Sources(environment);
    let entra = Entra {
        environment,
        refresh_enabled: sections.azure_credentials.enable_azure_ad_token_refresh,
        sources: &sources,
    };
    let azure = AzureAi::for_send(
        request.api_base,
        request.api_key,
        sections.azure_provider_globals.globals.azure_key.as_ref(),
        &server.shared.live_secrets,
        entra,
    )
    .await
    .map_err(|error| {
        let message = error.to_string();
        Box::new(value_failure(&message, request.model, request.provider))
    })?;
    operations
        .send_selected(&HostedConfig::Azure(azure), request, logging)
        .await
}
