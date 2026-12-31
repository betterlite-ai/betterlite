use betterlite_http::proxy::outbound::OutboundRequest;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_openai::image_generation::transport::ImageGenerationTransport;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use std::sync::PoisonError;
use tokio::sync::OnceCell;

use betterlite_context::media_config_selection::image_generation::ImageGenerationConfigTag;
use betterlite_core::api::image_generation_call::error::provider_failure;
use betterlite_core::api::image_generation_call::operations::{BranchAnswer, OpenAiRequest};
use betterlite_core::operation::image_generation::ImageGenerationResult;
use betterlite_error::dispatch::RawException;
use betterlite_openai::api::image_contracts::records::ImageResponse;
use betterlite_openai::image_generation::call::{
    ImageGenerationCall as SdkImageGenerationCall, prepare_image_call,
};
use betterlite_openai::image_generation::error::ImageGenerationSource;
use betterlite_openai::image_generation::request::send_image_generation;
use betterlite_provider::regional_host_dispatch::configs::RegionalImageKind;
use secrecy::{ExposeSecret, SecretString};

use super::seam::{Kept, RouteImageOperations, looked_up};

// openai_chat_completions.image_generation: the OpenAI SDK request that ModelScope and the OpenAI-compatible hosts share
pub(super) async fn send(
    operations: &RouteImageOperations<'_>,
    request: &OpenAiRequest<'_>,
) -> Result<BranchAnswer, Box<RawException>> {
    let model = request.model.unwrap_or_default();
    let mut optional_params = request.optional_params.clone();
    // a null or non-text prompt overrides the SDK's own field through its params, as the route sent it before
    if let Some(prompt) = &operations.prompt_override {
        optional_params.insert(String::from("prompt"), prompt.clone());
    }
    let (api_key, api_base) = credentials(operations, request).await?;
    let call = SdkImageGenerationCall {
        model: model.to_owned(),
        prompt: request.prompt.to_owned(),
        optional_params,
        api_key,
        api_base,
        organization: request.organization.map(str::to_owned),
        headers: (!request.headers.is_empty()).then(|| request.headers.clone()),
        timeout: request.timeout,
        delegate_async: false,
        now_seconds: request.now_seconds,
    };
    let prepared = prepare_image_call(call).map_err(|failure| raised(&failure.source, model))?;
    let transport = RecordingTransport {
        client: &operations.calls.executor.client,
        headers: operations.headers,
    };
    let outcome = send_image_generation(&prepared, &transport)
        .await
        .map_err(|source| raised(&source, model))?;
    let kept = ImageGenerationResult {
        reply: outcome.reply,
        body: outcome.original_response,
    };
    *operations
        .kept
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(Kept::Sdk(kept));
    Ok(BranchAnswer {
        response: ImageResponse::default(),
        hidden_model: None,
    })
}

// ModelScope's get_llm_provider reads MODELSCOPE_API_BASE, then MODELSCOPE_API_KEY, each only when the deployment left it out
async fn credentials(
    operations: &RouteImageOperations<'_>,
    request: &OpenAiRequest<'_>,
) -> Result<(Option<SecretString>, Option<String>), Box<RawException>> {
    let mut api_key = request.api_key.cloned();
    let mut api_base = request.api_base.map(str::to_owned);
    let picked = operations
        .picked
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let (Some(ImageGenerationConfigTag::ModelScope(_model)), Some(entry)) =
        (picked, operations.entry)
    else {
        return Ok((api_key, api_base));
    };
    let secrets = &operations.calls.generation.secrets;
    let names = RegionalImageKind::ModelScope.secret_names();
    let params = &entry.litellm_params;
    if params.api_base.as_deref().is_none_or(str::is_empty) {
        let read = looked_up(
            secrets.secret_str(names.base).await,
            request.model,
            "modelscope",
        )?;
        api_base = read
            .map(|base| base.expose_secret().to_owned())
            .or(api_base);
    }
    let given_key = params.api_key.as_ref().map(ExposeSecret::expose_secret);
    if given_key.is_none_or(str::is_empty) {
        let read = looked_up(
            secrets.first_str(names.keys).await,
            request.model,
            "modelscope",
        )?;
        api_key = read.or(api_key);
    }
    Ok((api_key, api_base))
}

// the SDK's status reaches exception_type, which maps an OpenAI failure by its code; no code is a connection error
fn raised(source: &ImageGenerationSource, model: &str) -> Box<RawException> {
    let message = source.to_string();
    let mut failure = provider_failure(500, &message, model, "openai", "APIError");
    failure.status_code = source.status().code();
    if failure.status_code.is_none() {
        failure.exception_type = String::from("APIConnectionError");
    }
    Box::new(failure)
}

// The SDK converts non-2xx replies into status errors without headers, so capture them at the transport boundary.
struct RecordingTransport<'call> {
    client: &'call ProxiedClient,
    headers: &'call OnceCell<ResponseHeaders>,
}

impl ImageGenerationTransport for RecordingTransport<'_> {
    async fn generate(&self, request: OutboundRequest) -> Result<UpstreamResponse, TransportError> {
        let response = self.client.generate(request).await?;
        let _previous = self.headers.set(ResponseHeaders::from(&response.headers));
        Ok(response)
    }
}
