use std::sync::{Mutex, PoisonError};

use betterlite_core::api::fal::edit::error::FalEditError;
use betterlite_core::api::fal::edit::reply::transform_image_edit_response;
use betterlite_core::api::fal::images::error::FalImageError;
use betterlite_core::api::fal::images::params::image_generation_body;
use betterlite_core::api::fal::images::settings::{DEFAULT_BASE_URL, FalImageSettings};
use betterlite_core::api::fal::{bria, ideogram, imagen, recraft, stable_diffusion};
use betterlite_core::api::image_generation_call::error::value_failure;
use betterlite_core::api::image_generation_call::operations::GenericRequest;
use betterlite_core::api::media_providers::Profile;
use betterlite_error::dispatch::RawException;
use betterlite_models::decisions::HiddenParams;
use betterlite_openai::api::image_contracts::records::{
    ImageData, ImageHeaders, ImageHttpResponse, ImageParams, ImageResponse,
};
use betterlite_provider::api::image_contracts::error::ImageContractError;
use betterlite_provider::api::image_contracts::generation::{
    BaseImageGenerationConfig, ImageGenerationReply, ImageGenerationRequest,
};
use betterlite_provider::api::image_contracts::shared::{ImageEnvironment, ImageUrlRequest};
use secrecy::ExposeSecret as _;

use super::super::super::success::now_seconds;
use super::super::seam::{
    Kept, RouteImageOperations, SecretNames, config_secrets, looked_up, text_param,
};

pub(super) struct Generation<'call> {
    settings: FalImageSettings,
    auth: ImageHeaders,
    profile: Profile,
    kept: &'call Mutex<Option<Kept>>,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum Failure {
    #[error(transparent)]
    Contract(#[from] ImageContractError),
    #[error(transparent)]
    Image(#[from] FalImageError),
    #[error(transparent)]
    Reply(#[from] FalEditError),
    #[error(transparent)]
    Ideogram(#[from] ideogram::error::IdeogramError),
    #[error(transparent)]
    Stable(#[from] stable_diffusion::error::StableDiffusionError),
}

pub(super) async fn resolve<'call>(
    operations: &'call RouteImageOperations<'_>,
    request: &GenericRequest<'_>,
    model: &str,
) -> Result<Generation<'call>, Box<RawException>> {
    let names = SecretNames {
        keys: &["FAL_AI_API_KEY"],
        base: "FAL_AI_API_BASE",
    };
    let base = text_param(request.litellm_params, "api_base");
    let read = config_secrets(
        &operations.calls.generation.secrets,
        &names,
        request.api_key,
        base,
    )
    .await;
    let found = looked_up(read, request.model, request.provider)?;
    let settings = FalImageSettings {
        api_key: found.key,
        api_base: found.base.map_or_else(
            || DEFAULT_BASE_URL.to_owned(),
            |explicit| explicit.expose_secret().to_owned(),
        ),
    };
    let auth = settings
        .authorize(&ImageHeaders::new(), request.api_key)
        .map_err(|error| {
            Box::new(value_failure(
                &error.to_string(),
                request.model,
                Some(request.provider),
            ))
        })?;
    Ok(Generation {
        settings,
        auth,
        profile: Profile::select(model),
        kept: &operations.kept,
    })
}

impl BaseImageGenerationConfig for Generation<'_> {
    type Error = Failure;

    fn get_supported_openai_params(&self, _model: &str) -> Vec<String> {
        self.profile
            .supported()
            .iter()
            .map(|name| (*name).to_owned())
            .collect()
    }

    fn map_openai_params(
        &self,
        _given: &ImageParams,
        optional: ImageParams,
        _model: &str,
        _drop: bool,
    ) -> ImageParams {
        optional
    }

    fn get_complete_url(&self, request: ImageUrlRequest<'_>) -> String {
        self.profile
            .url(&self.settings, request.api_base, request.model)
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
    ) -> Result<ImageParams, Failure> {
        Ok(image_generation_body(
            request.prompt,
            request.optional_params.clone(),
        ))
    }

    // ast-grep-ignore: no-long-names
    fn transform_image_generation_response(
        &self,
        reply: ImageGenerationReply<'_>,
    ) -> Result<ImageResponse, Failure> {
        let raw = reply.raw_response;
        let (status, headers, body) = (raw.status_code, &raw.headers, &raw.body);
        let response = reply.model_response;
        response.created = now_seconds();
        match self.profile {
            Profile::Bria => bria::append_singular_image(response, status, headers, body)?,
            Profile::Recraft => recraft::append_url_images(response, status, headers, body)?,
            Profile::Ideogram => {
                ideogram::reply::transform_reply(response, &mut HiddenParams::new(), raw)?
            }
            Profile::Stable => {
                stable_diffusion::reply::transform_reply(response, &mut HiddenParams::new(), raw)?
            }
            Profile::Imagen => {
                response.data = Some(imagen_data(raw)?);
            }
            Profile::Gpt
            | Profile::Nano
            | Profile::Generic
            | Profile::Bytedance(_)
            | Profile::Flux(_) => {
                // Edits use the same Fal image projection, including dimensions the generic response cannot carry.
                let full = transform_image_edit_response(status, headers, body, response.created)?;
                *self.kept.lock().unwrap_or_else(PoisonError::into_inner) = Some(Kept::Reply(full));
            }
        }
        Ok(response.clone())
    }
}

fn imagen_data(raw: &ImageHttpResponse) -> Result<Vec<ImageData>, Failure> {
    let mut images = imagen::ImagenImageResponse::default();
    imagen::project_response(raw.status_code, &raw.headers, &raw.body, &mut images)?;
    Ok(images
        .data
        .into_iter()
        .map(|image| ImageData {
            url: image.url,
            b64_json: None,
            revised_prompt: None,
        })
        .collect())
}

mod tests;
