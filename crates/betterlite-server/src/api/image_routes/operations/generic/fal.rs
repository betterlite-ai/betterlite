use std::sync::{Mutex, PoisonError};

use betterlite_core::api::fal::images::params::image_generation_body;
use betterlite_core::api::fal::images::settings::FalImageSettings;
use betterlite_core::api::image_generation_call::error::value_failure;
use betterlite_core::api::image_generation_call::operations::GenericRequest;
use betterlite_core::api::media_providers::error::FalConfigError;
use betterlite_core::api::media_providers::reply::FalImageAnswer;
use betterlite_core::api::media_providers::{FalImageConfig, fal_image_config};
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
    FAL_SECRETS, Kept, RouteImageOperations, config_secrets, looked_up, text_param,
};

#[derive(Debug, thiserror::Error)]
pub(super) enum FalCallError {
    #[error(transparent)]
    Contract(#[from] ImageContractError),
    #[error(transparent)]
    Config(#[from] FalConfigError),
}

// get_fal_ai_image_generation_config's profile behind B2450's handler, with the Key header its check built and the slot the route answers from
pub(super) struct FalGeneration<'call> {
    config: FalImageConfig,
    settings: FalImageSettings,
    auth: ImageHeaders,
    kept: &'call Mutex<Option<Kept>>,
}

impl BaseImageGenerationConfig for FalGeneration<'_> {
    type Error = FalCallError;

    fn get_supported_openai_params(&self, _model: &str) -> Vec<String> {
        let names = self.config.supported_openai_params();
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    // B998 ran the route's Fal mapper before the handler, and the handler never maps again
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
            .complete_url(&self.settings, request.api_base, request.model)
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
        let body = image_generation_body(request.prompt, request.optional_params.clone());
        Ok(body)
    }

    // ast-grep-ignore: no-long-names
    fn transform_image_generation_response(
        &self,
        reply: ImageGenerationReply<'_>,
    ) -> Result<ImageResponse, Self::Error> {
        match self
            .config
            .transform_response(reply.raw_response, now_seconds())?
        {
            // fal_images_to_image_objects keeps each image's width, height and content type, which B998's response has no place for
            FalImageAnswer::Fields(answered) => {
                let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
                *kept = Some(Kept::Reply(answered));
                Ok(reply.model_response.clone())
            }
            FalImageAnswer::Plain(filled) => Ok(filled),
        }
    }
}

// validate_environment reads FAL_AI_API_KEY without a key of the call's own and raises without one; get_complete_url then reads FAL_AI_API_BASE without a base
pub(super) async fn resolved_config<'call>(
    operations: &'call RouteImageOperations<'_>,
    request: &GenericRequest<'_>,
    model: &str,
) -> Result<FalGeneration<'call>, Box<RawException>> {
    let mut settings = FalImageSettings::default();
    let own_key = request
        .api_key
        .filter(|key| !key.expose_secret().is_empty());
    let own_base = text_param(request.litellm_params, "api_base");
    let secrets = &operations.calls.generation.secrets;
    let read = config_secrets(secrets, &FAL_SECRETS, own_key, own_base).await;
    let found = looked_up(read, request.model, request.provider)?;
    settings.api_key = found.key;
    let auth = settings
        .authorize(&ImageHeaders::new(), own_key)
        .map_err(|missing| {
            Box::new(value_failure(
                &missing.to_string(),
                request.model,
                Some(request.provider),
            ))
        })?;
    if let Some(base) = found.base {
        base.expose_secret().clone_into(&mut settings.api_base);
    }
    Ok(FalGeneration {
        config: fal_image_config(model),
        settings,
        auth,
        kept: &operations.kept,
    })
}
