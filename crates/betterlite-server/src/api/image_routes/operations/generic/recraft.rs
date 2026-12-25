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
use super::super::seam::{RouteImageOperations, configured_secret, text_param};

const API_KEY_SECRET: &str = "RECRAFT_API_KEY";
const API_BASE_SECRET: &str = "RECRAFT_API_BASE";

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
    let key_unset = own_key.is_none();
    let names = [API_KEY_SECRET];
    config.settings.api_key = configured_secret(
        operations,
        key_unset,
        &names,
        request.model,
        request.provider,
    )
    .await?;
    let auth = match config.validate_environment(ImageHeaders::new(), own_key) {
        Ok(headers) => headers,
        Err(missing) => {
            let message = missing.to_string();
            return Err(Box::new(value_failure(
                &message,
                request.model,
                Some(request.provider),
            )));
        }
    };
    let base_unset = text_param(request.litellm_params, "api_base").is_none_or(str::is_empty);
    let base = configured_secret(
        operations,
        base_unset,
        &[API_BASE_SECRET],
        request.model,
        request.provider,
    );
    if let Some(found) = base.await? {
        config.settings.api_base = found.expose_secret().to_owned();
    }
    Ok(RecraftGeneration { config, auth })
}
