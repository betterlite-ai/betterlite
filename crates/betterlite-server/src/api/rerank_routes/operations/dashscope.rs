use betterlite_core::api::rerank_provider_plan::dispatch::{Params, SendRequest, value_failure};
use betterlite_error::dispatch::RawException;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_openai::dashscope_family::FamilyEnv;
use betterlite_provider::api::rerank_contracts::OptionalRerankParams;
use betterlite_provider::api::rerank_operations::choice::{FamilyRefusal, map_with, refusal};
use betterlite_provider::regional_host_dispatch::configs::{family_rerank_config, rerank_config};

use super::ProxyOperations;

mod tests;

// map_options only maps parameters, so the brand's config maps them over an environment that read no name
pub(super) fn map_dashscope(
    brand: ProviderId,
    params: OptionalRerankParams<'_>,
    model: &str,
    provider: &str,
) -> Result<Params, Box<RawException>> {
    let unread = FamilyEnv {
        base: None,
        brand_key: None,
        fallback_key: None,
        rerank_base: None,
        image_base: None,
    };
    let Some(config) = family_rerank_config(brand, &unread) else {
        return Err(Box::new(refusal(model, provider, FamilyRefusal::NotWired)));
    };
    map_with(&config, params, model, provider)
}

// the brand's key and rerank base names are read right before the send, from what the dispatcher handed over
pub(super) async fn send_dashscope(
    operations: &ProxyOperations<'_>,
    brand: ProviderId,
    request: SendRequest<'_>,
    logging: &mut LoggingState,
) -> Result<RerankResponse, Box<RawException>> {
    let secrets = &operations.context.server.shared.live_secrets;
    let read = rerank_config(brand, request.api_key, request.api_base, secrets)
        .await
        .map_err(|error| {
            Box::new(value_failure(
                &error.to_string(),
                request.model,
                request.provider,
            ))
        })?;
    let Some(config) = read else {
        return Err(Box::new(refusal(
            request.model,
            request.provider,
            FamilyRefusal::NotWired,
        )));
    };
    operations.send_selected(&config, request, logging).await
}
