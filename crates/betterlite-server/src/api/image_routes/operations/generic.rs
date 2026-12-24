use std::convert::Infallible;

use betterlite_context::media_config_selection::image_generation::ImageGenerationConfigTag;
use betterlite_core::api::image_generation_call::error::provider_failure;
use betterlite_core::api::image_generation_call::operations::{BranchAnswer, GenericRequest};
use betterlite_error::dispatch::RawException;
use betterlite_http::client_kind::ClientKind;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use betterlite_provider::api::image_contracts::generation::BaseImageGenerationConfig;
use betterlite_provider::api::image_generation_http::error::ImageGenerationError;
use betterlite_provider::api::image_generation_http::log::{ImageGenerationLogger, PreCallRecord};
use betterlite_provider::api::image_generation_http::{
    ClientSource, ImageGenerationCall, ImageGenerationDeps, prepare, send as send_generation,
};
use betterlite_provider::regional_host_dispatch::configs::{RegionalImageKind, image_kind};

use super::seam::{RouteImageOperations, not_supported};

mod dashscope;
mod stability;

// llm_http_handler.image_generation_handler for the tags whose BaseImageGenerationConfig the route has
pub(super) async fn send(
    operations: &RouteImageOperations<'_>,
    request: &GenericRequest<'_>,
) -> Result<BranchAnswer, Box<RawException>> {
    if matches!(request.config, ImageGenerationConfigTag::Stability(_)) {
        let config = stability::resolved_config(operations, request).await?;
        return generated(operations, request, &config).await;
    }
    match image_kind(&request.config) {
        Some(RegionalImageKind::Family(brand)) => {
            let config = dashscope::resolved_config(operations, request, brand).await?;
            generated(operations, request, &config).await
        }
        Some(RegionalImageKind::ModelScope) | None => {
            Err(not_supported(request.provider, request.model))
        }
    }
}

// B2450's prepare and send over a config whose key and base reads the call already answered
async fn generated<Config>(
    operations: &RouteImageOperations<'_>,
    request: &GenericRequest<'_>,
    config: &Config,
) -> Result<BranchAnswer, Box<RawException>>
where
    Config: BaseImageGenerationConfig,
{
    let deps = ImageGenerationDeps {
        config,
        source: &RouteClients {
            client: operations.calls.executor.client.clone(),
        },
        supplied: None,
    };
    let call = ImageGenerationCall {
        model: request.model.unwrap_or_default(),
        prompt: request.prompt,
        optional_params: request.optional_params,
        litellm_params: request.litellm_params,
        extra_headers: None,
        extra_body: None,
        fake_stream: false,
        litellm_metadata: None,
        // the call's own key already went into the config's key check
        api_key: None,
        timeout: request.timeout,
    };
    let prepared = prepare(
        &deps,
        ClientKind::Asynchronous,
        &call,
        &mut UnrecordedPreCall,
    )
    .map_err(|failure| raised(&failure, request))?;
    let outcome = send_generation(prepared)
        .await
        .map_err(|failure| raised(&failure, request))?;
    Ok(BranchAnswer {
        response: outcome.response,
        hidden_model: None,
    })
}

// the api_base B998 wrote into litellm_params, which get_complete_url takes before any secret
fn given_base<'request>(request: &GenericRequest<'request>) -> Option<&'request str> {
    match request.litellm_params.get("api_base") {
        Some(Json::Text(base)) => Some(base.as_str()),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            None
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
