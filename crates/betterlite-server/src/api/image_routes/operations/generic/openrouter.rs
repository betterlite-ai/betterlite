use std::num::TryFromIntError;
use std::sync::{Mutex, PoisonError};

use betterlite_core::api::image_generation_call::operations::GenericRequest;
use betterlite_error::dispatch::RawException;
use betterlite_openai::api::image_contracts::records::{ImageHeaders, ImageParams, ImageResponse};
use betterlite_openai::openrouter_chat::error::OpenRouterError;
use betterlite_openai::openrouter_image::generation::{
    complete_url, request_body, transform_response, validate_environment,
};
use betterlite_openai::openrouter_image::shared::{
    ImageHiddenParams, SUPPORTED_PARAMS, resolved_key,
};
use betterlite_provider::api::image_contracts::error::ImageContractError;
use betterlite_provider::api::image_contracts::generation::{
    BaseImageGenerationConfig, ImageGenerationReply, ImageGenerationRequest,
};
use betterlite_provider::api::image_contracts::shared::{ImageEnvironment, ImageUrlRequest};

use super::super::seam::{Kept, RouteImageOperations, configured_secret};

#[derive(Debug, thiserror::Error)]
pub(in crate::api::image_routes::operations) enum OpenRouterCallError {
    #[error(transparent)]
    Contract(#[from] ImageContractError),
    #[error(transparent)]
    Reply(#[from] OpenRouterError),
    #[error("the OpenRouter hidden params could not be written as JSON: {0}")]
    Hidden(#[source] serde_json::Error),
    #[error("the clock's {0} seconds do not fit a timestamp")]
    Clock(u64, #[source] TryFromIntError),
}

// OpenRouterImageGenerationConfig behind B2450's handler; its reply's hidden params wait in kept for the route's cost header
pub(in crate::api::image_routes::operations) struct OpenRouterGeneration<'call> {
    pub(in crate::api::image_routes::operations) auth: ImageHeaders,
    pub(in crate::api::image_routes::operations) kept: &'call Mutex<Option<Kept>>,
    // ChatExecutor's clock, in Unix seconds
    pub(in crate::api::image_routes::operations) clock: fn() -> u64,
}

impl BaseImageGenerationConfig for OpenRouterGeneration<'_> {
    type Error = OpenRouterCallError;

    fn get_supported_openai_params(&self, _model: &str) -> Vec<String> {
        Vec::from(SUPPORTED_PARAMS.map(str::to_owned))
    }

    // B998 ran the route's OpenRouter mapper before the handler, and the handler never maps again
    fn map_openai_params(
        &self,
        _non_default_params: &ImageParams,
        optional_params: ImageParams,
        _model: &str,
        _drop_params: bool,
    ) -> ImageParams {
        optional_params
    }

    fn get_complete_url(&self, request: ImageUrlRequest<'_>) -> String {
        complete_url(request.api_base)
    }

    fn validate_environment(&self, request: ImageEnvironment<'_>) -> ImageHeaders {
        let mut headers = request.headers.clone();
        headers.extend(self.auth.clone());
        headers
    }

    // ast-grep-ignore: no-long-names
    fn transform_image_generation_request(
        &self,
        request: ImageGenerationRequest<'_>,
    ) -> Result<ImageParams, Self::Error> {
        Ok(request_body(
            request.model,
            request.prompt,
            request.optional_params,
        ))
    }

    // ast-grep-ignore: no-long-names
    fn transform_image_generation_response(
        &self,
        reply: ImageGenerationReply<'_>,
    ) -> Result<ImageResponse, Self::Error> {
        let mut model_response = reply.model_response.clone();
        // ImageResponse() stamps its creation time, which B2450's empty target leaves at zero
        let seconds = (self.clock)();
        model_response.created =
            i64::try_from(seconds).map_err(|source| OpenRouterCallError::Clock(seconds, source))?;
        let empty = ImageHiddenParams::default();
        let (response, hidden) =
            transform_response(reply.raw_response, model_response, empty, reply.model)?;
        let params = serde_json::to_value(&hidden)
            .and_then(serde_json::from_value)
            .map_err(OpenRouterCallError::Hidden)?;
        *self.kept.lock().unwrap_or_else(PoisonError::into_inner) = Some(Kept::Hidden(params));
        Ok(response)
    }
}

// validate_environment takes the call's key, then litellm.api_key, then OPENROUTER_API_KEY, and sends Bearer None without any
pub(super) async fn resolved_config<'call>(
    operations: &'call RouteImageOperations<'_>,
    request: &GenericRequest<'_>,
) -> Result<OpenRouterGeneration<'call>, Box<RawException>> {
    let global_key = operations.calls.generation.settings.api_key.as_ref();
    let unset = resolved_key([request.api_key, global_key, None]).is_none();
    let names = ["OPENROUTER_API_KEY"];
    let secret = configured_secret(operations, unset, &names, request.model, request.provider);
    let environment_key = secret.await?;
    let auth = validate_environment(
        ImageHeaders::new(),
        request.api_key,
        global_key,
        environment_key.as_ref(),
    );
    Ok(OpenRouterGeneration {
        auth,
        kept: &operations.kept,
        clock: operations.calls.executor.clock,
    })
}
