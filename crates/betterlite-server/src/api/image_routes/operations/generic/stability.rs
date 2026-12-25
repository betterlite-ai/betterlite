use std::collections::BTreeMap;

use betterlite_core::api::image_generation_call::error::value_failure;
use betterlite_core::api::image_generation_call::operations::GenericRequest;
use betterlite_core::api::stability::generation::error::StabilityGenerationError;
use betterlite_core::api::stability::generation::reply::{
    StabilityReplyError, decode_stability_image,
};
use betterlite_core::api::stability::generation::{
    StabilityGenerationSettings, StabilityImageGenerationConfig,
};
use betterlite_error::dispatch::RawException;
use betterlite_openai::api::image_contracts::records::{ImageHeaders, ImageParams, ImageResponse};
use betterlite_provider::api::image_contracts::error::ImageContractError;
use betterlite_provider::api::image_contracts::generation::{
    BaseImageGenerationConfig, ImageGenerationReply, ImageGenerationRequest,
};
use betterlite_provider::api::image_contracts::shared::{ImageEnvironment, ImageUrlRequest};
use secrecy::ExposeSecret as _;

use super::super::super::success::now_seconds;
use super::super::seam::{RouteImageOperations, looked_up, text_param};

const API_KEY_SECRET: &str = "STABILITY_API_KEY";
const API_BASE_SECRET: &str = "STABILITY_API_BASE";

#[derive(Debug, thiserror::Error)]
pub(super) enum StabilityCallError {
    #[error(transparent)]
    Contract(#[from] ImageContractError),
    #[error(transparent)]
    Generation(#[from] StabilityGenerationError),
    #[error(transparent)]
    Reply(#[from] StabilityReplyError),
    #[error("the Stability AI request body is not a JSON object")]
    Body(#[source] serde_json::Error),
}

// StabilityImageGenerationConfig behind B2450's handler, with the headers its key check built before the handler ran
pub(super) struct StabilityGeneration {
    config: StabilityImageGenerationConfig,
    auth: ImageHeaders,
}

impl BaseImageGenerationConfig for StabilityGeneration {
    type Error = StabilityCallError;

    fn get_supported_openai_params(&self, _model: &str) -> Vec<String> {
        StabilityImageGenerationConfig::SUPPORTED_OPENAI_PARAMS
            .iter()
            .map(|name| (*name).to_owned())
            .collect()
    }

    // B998 ran the route's Stability mapper before the handler, and the handler never maps again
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
        self.config
            .get_complete_url(request.api_base, request.model)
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
        // ast-grep-ignore: no-long-names
        let body = StabilityImageGenerationConfig::transform_image_generation_request(
            request.prompt,
            request.optional_params,
        )?;
        // LiteLLM hands the request's dict to httpx as the form's data fields
        serde_json::to_value(body)
            .and_then(serde_json::from_value)
            .map_err(StabilityCallError::Body)
    }

    // ast-grep-ignore: no-long-names
    fn transform_image_generation_response(
        &self,
        reply: ImageGenerationReply<'_>,
    ) -> Result<ImageResponse, Self::Error> {
        // ImageResponse() stamps its creation time, which B2450's empty target leaves at zero
        reply.model_response.created = now_seconds();
        decode_stability_image(reply.raw_response, reply.model_response)?;
        Ok(reply.model_response.clone())
    }

    fn use_multipart_form_data(&self) -> bool {
        StabilityImageGenerationConfig::MULTIPART_FORM_DATA
    }
}

// validate_environment reads STABILITY_API_KEY without a key of the call's own and raises without one; get_complete_url then reads STABILITY_API_BASE without a base
pub(super) async fn resolved_config(
    operations: &RouteImageOperations<'_>,
    request: &GenericRequest<'_>,
) -> Result<StabilityGeneration, Box<RawException>> {
    let secrets = &operations.calls.generation.secrets;
    // the settings start from an empty environment, so every value below comes from the call or a secret read
    let mut config = StabilityImageGenerationConfig {
        settings: StabilityGenerationSettings::from_environment(&BTreeMap::<String, String>::new()),
    };
    let own_key = request
        .api_key
        .filter(|key| !key.expose_secret().is_empty());
    if own_key.is_none() {
        config.settings.api_key = looked_up(
            secrets.secret_str(API_KEY_SECRET).await,
            request.model,
            request.provider,
        )?;
    }
    let auth = config
        .validate_environment(ImageHeaders::new(), own_key)
        .map_err(|missing| {
            let message = missing.to_string();
            Box::new(value_failure(
                &message,
                request.model,
                Some(request.provider),
            ))
        })?;
    if text_param(request.litellm_params, "api_base").is_none_or(str::is_empty) {
        let base = looked_up(
            secrets.secret_str(API_BASE_SECRET).await,
            request.model,
            request.provider,
        )?;
        if let Some(found) = base {
            found
                .expose_secret()
                .clone_into(&mut config.settings.api_base);
        }
    }
    Ok(StabilityGeneration { config, auth })
}
