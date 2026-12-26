use betterlite_core::api::rerank_provider_plan::dispatch::{Params, SendRequest, value_failure};
use betterlite_error::dispatch::RawException;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_provider::api::rerank_contracts::OptionalRerankParams;
use betterlite_provider::api::rerank_operations::choice::{FamilyRefusal, map_with, refusal};
use betterlite_provider::regional_host_dispatch::configs::{
    EMPTY_ENV, family, rerank_config, rerank_from_env,
};

use super::ProxyOperations;

pub(super) mod tests;

pub(super) fn map(
    brand: ProviderId,
    params: OptionalRerankParams<'_>,
    model: &str,
    provider: &str,
) -> Result<Params, Box<RawException>> {
    let selected = family(brand)
        .ok_or_else(|| Box::new(refusal(model, provider, FamilyRefusal::Unsupported)))?;
    let config = rerank_from_env(selected, &EMPTY_ENV);
    map_with(&config, params, model, provider)
}

pub(super) async fn send(
    operations: &ProxyOperations<'_>,
    brand: ProviderId,
    request: SendRequest<'_>,
    logging: &mut LoggingState,
) -> Result<RerankResponse, Box<RawException>> {
    let secrets = &operations.context.server.shared.live_secrets;
    let config = rerank_config(brand, request.api_key, request.api_base, secrets)
        .await
        .map_err(|error| {
            Box::new(value_failure(
                &error.to_string(),
                request.model,
                request.provider,
            ))
        })?
        .ok_or_else(|| {
            Box::new(refusal(
                request.model,
                request.provider,
                FamilyRefusal::Unsupported,
            ))
        })?;
    operations.send_selected(&config, request, logging).await
}
