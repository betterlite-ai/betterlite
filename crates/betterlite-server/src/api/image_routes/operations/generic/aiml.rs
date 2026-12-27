use betterlite_config::sections::compatible_image_credentials::{Host, Settings};
use betterlite_core::api::image_generation_call::error::value_failure;
use betterlite_core::api::image_generation_call::operations::GenericRequest;
use betterlite_error::dispatch::RawException;
use betterlite_openai::api::image_contracts::records::{ImageHeaders, ImageParams, ImageResponse};
use betterlite_openai::compatible_image_hosts::credentials::{complete_url, validate_environment};
use betterlite_openai::compatible_image_hosts::error::{
    CompatibleImageReplyError, ImageOptionError,
};
use betterlite_openai::compatible_image_hosts::options::{request_body, supported_params};
use betterlite_openai::compatible_image_hosts::reply::decode_compatible_image_reply;
use betterlite_provider::api::image_contracts::error::ImageContractError;
use betterlite_provider::api::image_contracts::generation::{
    BaseImageGenerationConfig, ImageGenerationReply, ImageGenerationRequest,
};
use betterlite_provider::api::image_contracts::shared::{ImageEnvironment, ImageUrlRequest};
use secrecy::ExposeSecret as _;

use super::super::super::success::now_seconds;
use super::super::seam::{RouteImageOperations, configured_secret};

const API_KEY_SECRETS: [&str; 2] = ["AIML_API_KEY", "AIMLAPI_KEY"];

#[derive(Debug, thiserror::Error)]
pub(super) enum AimlCallError {
    #[error(transparent)]
    Contract(#[from] ImageContractError),
    #[error(transparent)]
    Options(ImageOptionError),
    #[error(transparent)]
    Reply(CompatibleImageReplyError),
}

// AimlImageGenerationConfig behind B2450's handler, with the Bearer and Content-Type headers its key check built before the handler ran
pub(super) struct AimlGeneration {
    settings: Settings,
    auth: ImageHeaders,
}

impl BaseImageGenerationConfig for AimlGeneration {
    type Error = AimlCallError;

    fn get_supported_openai_params(&self, model: &str) -> Vec<String> {
        supported_params(Host::Aiml, model)
            .iter()
            .map(|name| (*name).to_owned())
            .collect()
    }

    // B998 ran the route's AIML mapper before the handler, and the handler never maps again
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
        complete_url(Host::Aiml, &self.settings, request.api_base)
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
        request_body(
            Host::Aiml,
            request.model,
            request.prompt,
            request.optional_params,
        )
        .map_err(AimlCallError::Options)
    }

    // ast-grep-ignore: no-long-names
    fn transform_image_generation_response(
        &self,
        reply: ImageGenerationReply<'_>,
    ) -> Result<ImageResponse, Self::Error> {
        let mut model_response = reply.model_response.clone();
        // ImageResponse() stamps its creation time, which B2450's empty target leaves at zero
        model_response.created = now_seconds();
        decode_compatible_image_reply(Host::Aiml, reply.raw_response, model_response)
            .map_err(AimlCallError::Reply)
    }
}

// validate_environment reads AIML_API_KEY, then AIMLAPI_KEY, without a key of the call's own and raises without one
pub(super) async fn resolved_config(
    operations: &RouteImageOperations<'_>,
    request: &GenericRequest<'_>,
) -> Result<AimlGeneration, Box<RawException>> {
    let own_key = request
        .api_key
        .filter(|key| !key.expose_secret().is_empty());
    let secret_key = configured_secret(
        operations,
        own_key.is_none(),
        &API_KEY_SECRETS,
        request.model,
        request.provider,
    );
    let settings = Settings {
        // get_llm_provider already answered api_base, AIML_API_BASE or AIML's default, so the config never reads the base again
        aiml_api_base: None,
        aiml_api_key: secret_key.await?,
        cometapi_api_base: None,
        cometapi_api_key: None,
    };
    let auth = validate_environment(Host::Aiml, &settings, own_key, &ImageHeaders::new()).map_err(
        |missing| {
            let message = missing.to_string();
            Box::new(value_failure(
                &message,
                request.model,
                Some(request.provider),
            ))
        },
    )?;
    Ok(AimlGeneration { settings, auth })
}
