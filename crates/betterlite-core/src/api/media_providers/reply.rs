use betterlite_models::decisions::HiddenParams;
use betterlite_openai::api::image_contracts::records::{
    ImageData, ImageHttpResponse, ImageResponse,
};
use betterlite_openai::image_generation::reply::ImageGenerationReply;

use crate::api::fal::edit::error::FalEditError;
use crate::api::fal::edit::reply::transform_image_edit_response;
use crate::api::fal::imagen::ImagenImageResponse;
use crate::api::fal::{bria, ideogram, imagen, recraft, stable_diffusion};
use crate::api::media_providers::FalImageConfig;
use crate::api::media_providers::error::FalConfigError;

// a profile whose images keep their provider fields answers the reply itself; a url-only profile fills the ImageResponse
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FalImageAnswer {
    Fields(ImageGenerationReply),
    Plain(ImageResponse),
}

// each profile's transform_image_generation_response; the seed and timings it hides never reach the answer
pub fn transform_response(
    config: FalImageConfig,
    reply: &ImageHttpResponse,
    created_seconds: i64,
) -> Result<FalImageAnswer, FalConfigError> {
    let (status, headers, body) = (reply.status_code, &reply.headers, reply.body.as_slice());
    let mut filled = ImageResponse {
        created: created_seconds,
        data: None,
        usage: None,
    };
    let mut hidden = HiddenParams::new();
    match config {
        // FalAIBaseConfig's fal_images_to_image_objects, which the Flux and ByteDance transforms and the edit config also run
        FalImageConfig::GptImage2
        | FalImageConfig::NanoBanana
        | FalImageConfig::Flux(_)
        | FalImageConfig::Bytedance(_)
        | FalImageConfig::Generic => {
            // LiteLLM's generation configs raise their own reply errors, never the edit config's parse message
            return match transform_image_edit_response(status, headers, body, created_seconds) {
                Ok(answered) => Ok(FalImageAnswer::Fields(answered)),
                Err(FalEditError::Reply { source }) => Err(FalConfigError::Fal(source)),
                Err(other) => Err(FalConfigError::Edit(other)),
            };
        }
        FalImageConfig::Imagen4 => filled.data = Some(imagen_images(reply)?),
        FalImageConfig::RecraftV3 => {
            recraft::append_url_images(&mut filled, status, headers, body)?;
        }
        FalImageConfig::Bria => bria::append_singular_image(&mut filled, status, headers, body)?,
        FalImageConfig::IdeogramV3 => {
            ideogram::reply::transform_reply(&mut filled, &mut hidden, reply)?;
        }
        FalImageConfig::StableDiffusion => {
            stable_diffusion::reply::transform_reply(&mut filled, &mut hidden, reply)?;
        }
    }
    Ok(FalImageAnswer::Plain(filled))
}

// FalAIImagen4Config keeps each image's url and base64 text and drops the rest
fn imagen_images(reply: &ImageHttpResponse) -> Result<Vec<ImageData>, FalConfigError> {
    let mut projected = ImagenImageResponse::default();
    imagen::project_response(
        reply.status_code,
        &reply.headers,
        &reply.body,
        &mut projected,
    )?;
    let images = projected.data.into_iter().map(|image| ImageData {
        b64_json: image.b64_json,
        revised_prompt: None,
        url: image.url,
    });
    Ok(images.collect())
}
