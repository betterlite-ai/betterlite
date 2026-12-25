use std::collections::BTreeMap;

use betterlite_core::api::image_generation_call::error::value_failure;
use betterlite_core::api::image_generation_call::operations::GenericRequest;
use betterlite_core::api::recraft::error::RecraftError;
use betterlite_core::api::recraft::generation::RecraftImageGenerationConfig;
// ast-grep-ignore: no-long-names
use betterlite_core::api::recraft::generation::get_recraft_image_generation_config as recraft_config;
use betterlite_core::api::recraft::reply::RecraftReplyError;
use betterlite_error::dispatch::RawException;
use betterlite_openai::api::image_contracts::records::{ImageHeaders, ImageParams, ImageResponse};
use betterlite_provider::api::image_contracts::error::ImageContractError;
use betterlite_provider::api::image_contracts::generation::{
    BaseImageGenerationConfig, ImageGenerationReply, ImageGenerationRequest,
};
use betterlite_provider::api::image_contracts::shared::{ImageEnvironment, ImageUrlRequest};
use secrecy::ExposeSecret as _;

use super::super::super::success::now_seconds;
use super::super::seam::{
    RECRAFT_SECRETS, RouteImageOperations, config_secrets, looked_up, text_param,
};

#[derive(Debug, thiserror::Error)]
pub(super) enum RecraftCallError {
    #[error(transparent)]
    Contract(#[from] ImageContractError),
    #[error(transparent)]
    Request(#[from] RecraftError),
    #[error(transparent)]
    Reply(#[from] RecraftReplyError),
    #[error("the Recraft request body is not a JSON object")]
    Body(#[source] serde_json::Error),
}

// RecraftImageGenerationConfig behind B2450's handler, with the Bearer header its key check built before the handler ran
pub(super) struct RecraftGeneration {
    config: RecraftImageGenerationConfig,
    auth: ImageHeaders,
}

impl BaseImageGenerationConfig for RecraftGeneration {
    type Error = RecraftCallError;

    fn get_supported_openai_params(&self, _model: &str) -> Vec<String> {
        RecraftImageGenerationConfig::SUPPORTED_OPENAI_PARAMS
            .iter()
            .map(|name| (*name).to_owned())
            .collect()
    }

    // B998 ran the route's Recraft mapper before the handler, and the handler never maps again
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
        self.config.get_complete_url(request.api_base)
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
        let body = RecraftImageGenerationConfig::transform_image_generation_request(
            request.model,
            request.prompt,
            request.optional_params,
        )?;
        serde_json::to_value(body)
            .and_then(serde_json::from_value)
            .map_err(RecraftCallError::Body)
    }

    // ast-grep-ignore: no-long-names
    fn transform_image_generation_response(
        &self,
        reply: ImageGenerationReply<'_>,
    ) -> Result<ImageResponse, Self::Error> {
        // ImageResponse() stamps its creation time, which B2450's empty target leaves at zero
        reply.model_response.created = now_seconds();
        // ast-grep-ignore: no-long-names
        RecraftImageGenerationConfig::transform_image_generation_response(
            reply.raw_response,
            reply.model_response,
        )?;
        Ok(reply.model_response.clone())
    }
}

// validate_environment reads RECRAFT_API_KEY without a key of the call's own and raises without one; get_complete_url then reads RECRAFT_API_BASE without a base
pub(super) async fn resolved_config(
    operations: &RouteImageOperations<'_>,
    request: &GenericRequest<'_>,
) -> Result<RecraftGeneration, Box<RawException>> {
    let model = request.model.unwrap_or_default();
    // an empty environment leaves the key unset and the base at Recraft's default, so the reads below decide both
    let mut config = recraft_config(model, &BTreeMap::<String, String>::new());
    let own_key = request
        .api_key
        .filter(|key| !key.expose_secret().is_empty());
    let own_base = text_param(request.litellm_params, "api_base");
    let secrets = &operations.calls.generation.secrets;
    let read = config_secrets(secrets, &RECRAFT_SECRETS, own_key, own_base).await;
    let found = looked_up(read, request.model, request.provider)?;
    config.settings.api_key = found.key;
    let auth = config
        .validate_environment(ImageHeaders::new(), own_key)
        .map_err(|missing| {
            Box::new(value_failure(
                &missing.to_string(),
                request.model,
                Some(request.provider),
            ))
        })?;
    if let Some(base) = found.base {
        base.expose_secret()
            .clone_into(&mut config.settings.api_base);
    }
    Ok(RecraftGeneration { config, auth })
}
