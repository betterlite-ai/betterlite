use std::convert::Infallible;

use betterlite_core::api::image_generation_call::error::provider_failure;
use betterlite_core::api::image_generation_call::operations::{BranchAnswer, GenericRequest};
use betterlite_error::dispatch::RawException;
use betterlite_http::proxy::ProxiedClient;
use betterlite_provider::api::image_generation_http::ClientSource;
use betterlite_provider::api::image_generation_http::error::ImageGenerationError;
use betterlite_provider::api::image_generation_http::log::{ImageGenerationLogger, PreCallRecord};
use betterlite_provider::regional_host_dispatch::configs::{RegionalImageKind, image_kind};

use super::seam::{RouteImageOperations, not_supported};

mod dashscope;

// llm_http_handler.image_generation_handler for the tags whose BaseImageGenerationConfig the route has
pub(super) async fn send(
    operations: &RouteImageOperations<'_>,
    request: &GenericRequest<'_>,
) -> Result<BranchAnswer, Box<RawException>> {
    match image_kind(&request.config) {
        Some(RegionalImageKind::Family(brand)) => dashscope::send(operations, request, brand).await,
        Some(RegionalImageKind::ModelScope) | None => {
            Err(not_supported(request.provider, request.model))
        }
    }
}

// the route's one outbound client; no call passes its own, so ssl_verify is the client's own setting
struct RouteClients {
    client: ProxiedClient,
}

impl ClientSource for RouteClients {
    type Client = ProxiedClient;
    type Error = Infallible;

    fn client(&self, _ssl_verify: Option<bool>) -> Result<ProxiedClient, Infallible> {
        Ok(self.client.clone())
    }
}

// B998's log stage already recorded the call on the logging object, and the route keeps no pre-call record of its own
struct UnrecordedPreCall;

impl ImageGenerationLogger for UnrecordedPreCall {
    fn pre_call(&mut self, _record: PreCallRecord<'_>) {}
}

// a status the provider answered keeps its code; anything that failed before or after the send is a 500
fn raised(failure: &ImageGenerationError, request: &GenericRequest<'_>) -> Box<RawException> {
    let model = request.model.unwrap_or_default();
    let status = match failure {
        ImageGenerationError::Provider(provider) => provider.status_code,
        ImageGenerationError::Config(_)
        | ImageGenerationError::Client(_)
        | ImageGenerationError::FieldType { .. }
        | ImageGenerationError::HeadersType
        | ImageGenerationError::HeaderType { .. }
        | ImageGenerationError::RequestUrl { .. }
        | ImageGenerationError::HeaderName { .. }
        | ImageGenerationError::HeaderValue { .. }
        | ImageGenerationError::HeaderText { .. }
        | ImageGenerationError::FormValue { .. }
        | ImageGenerationError::Encode(_) => 500,
    };
    let message = failure.to_string();
    Box::new(provider_failure(
        status,
        &message,
        model,
        request.provider,
        "BaseLLMException",
    ))
}
