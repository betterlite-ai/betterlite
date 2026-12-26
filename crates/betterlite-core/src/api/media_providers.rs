pub mod error;
pub mod reply;
mod tests;
pub mod topaz;

use betterlite_models::catalog::ModelCatalog;
use betterlite_openai::api::image_contracts::records::ImageParams;

use crate::api::fal::bytedance::{BytedanceModel, MAPPING_PROFILE};
use crate::api::fal::flux::FluxProfile;
use crate::api::fal::gpt_image::GPT_OPENAI_PARAMS;
use crate::api::fal::images::params::GENERIC_OPENAI_PARAMS;
use crate::api::fal::images::settings::FalImageSettings;
use crate::api::fal::{
    bria, gpt_image, ideogram, imagen, images, nano_banana, recraft, stable_diffusion,
};
use crate::api::media_providers::error::FalConfigError;

// The configuration get_fal_ai_image_generation_config answers for a Fal model
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FalImageConfig {
    GptImage2,
    NanoBanana,
    Imagen4,
    RecraftV3,
    Bria,
    Flux(FluxProfile),
    Bytedance(BytedanceModel),
    IdeogramV3,
    StableDiffusion,
    Generic,
}

// LiteLLM's substring tests in source order, so a name that holds two markers keeps the earlier profile
const PROFILES: [(&[&str], FalImageConfig); 12] = [
    (&["gpt-image-2"], FalImageConfig::GptImage2),
    (
        &["nano-banana", "gemini-25-flash-image"],
        FalImageConfig::NanoBanana,
    ),
    (&["imagen4", "imagen-4"], FalImageConfig::Imagen4),
    (&["recraft"], FalImageConfig::RecraftV3),
    (&["bria"], FalImageConfig::Bria),
    (&["flux-pro"], FalImageConfig::Flux(FluxProfile::ProV11)),
    (
        &["flux/dev", "flux-dev"],
        FalImageConfig::Flux(FluxProfile::Dev),
    ),
    (
        &["flux/schnell", "flux-schnell", "schnell"],
        FalImageConfig::Flux(FluxProfile::Schnell),
    ),
    (
        &["bytedance/seedream"],
        FalImageConfig::Bytedance(BytedanceModel::SeedreamV3),
    ),
    (
        &["bytedance/dreamina"],
        FalImageConfig::Bytedance(BytedanceModel::DreaminaV31),
    ),
    (&["ideogram"], FalImageConfig::IdeogramV3),
    (&["stable-diffusion"], FalImageConfig::StableDiffusion),
];

// a flux-pro model that also says ultra takes the v1.1 ultra profile
#[must_use]
pub fn fal_image_config(model: &str) -> FalImageConfig {
    let lowered = model.to_lowercase();
    let picked = PROFILES
        .iter()
        .find(|(markers, _config)| markers.iter().any(|marker| lowered.contains(marker)))
        .map_or(FalImageConfig::Generic, |(_markers, config)| *config);
    if picked == FalImageConfig::Flux(FluxProfile::ProV11) && lowered.contains("ultra") {
        return FalImageConfig::Flux(FluxProfile::Ultra);
    }
    picked
}

// what a profile's map_openai_params reads beside the params; only GPT Image 2's quality reads the model cost map
#[derive(Debug, Clone, Copy)]
pub struct FalMapping<'call> {
    pub model: &'call str,
    pub drop_params: bool,
    pub catalog: &'call ModelCatalog,
}

impl FalImageConfig {
    #[must_use]
    pub const fn supported_openai_params(self) -> &'static [&'static str] {
        match self {
            Self::GptImage2 => &GPT_OPENAI_PARAMS,
            Self::NanoBanana
            | Self::Imagen4
            | Self::RecraftV3
            | Self::Bria
            | Self::Flux(_)
            | Self::Bytedance(_)
            | Self::IdeogramV3
            | Self::StableDiffusion
            | Self::Generic => &GENERIC_OPENAI_PARAMS,
        }
    }

    pub fn map_openai_params(
        self,
        given: &ImageParams,
        optional: ImageParams,
        call: FalMapping<'_>,
    ) -> Result<ImageParams, FalConfigError> {
        let FalMapping {
            model,
            drop_params: drop,
            catalog,
        } = call;
        Ok(match self {
            Self::GptImage2 => {
                gpt_image::params::map_openai_params(given, optional, model, drop, catalog)?
            }
            Self::NanoBanana => nano_banana::map_openai_params(given, optional, model, drop)?,
            Self::Imagen4 => imagen::map_openai_params(given, optional, model, drop)?,
            Self::RecraftV3 => recraft::map_openai_params(given, optional, model, drop)?,
            Self::Bria => bria::map_openai_params(given, optional, model, drop)?,
            Self::Flux(profile) => profile.map_openai_params(given, optional, model, drop)?,
            // both ByteDance classes map like Flux Schnell
            Self::Bytedance(_model) => {
                MAPPING_PROFILE.map_openai_params(given, optional, model, drop)?
            }
            Self::IdeogramV3 => ideogram::params::map_openai_params(given, optional, model, drop)?,
            Self::StableDiffusion => {
                stable_diffusion::params::map_openai_params(given, optional, model, drop)?
            }
            Self::Generic => images::params::map_openai_params(given, optional, model, drop)?,
        })
    }

    // FalAIBaseConfig posts to the base alone when a profile names no endpoint, as the generic one does
    #[must_use]
    pub fn complete_url(
        self,
        settings: &FalImageSettings,
        api_base: Option<&str>,
        model: &str,
    ) -> String {
        match self {
            Self::GptImage2 => gpt_image::complete_url(settings, api_base, model),
            Self::NanoBanana => settings.complete_url(api_base, &nano_banana::endpoint(model)),
            Self::Imagen4 => settings.complete_url(api_base, imagen::ENDPOINT),
            Self::RecraftV3 => settings.complete_url(api_base, recraft::ENDPOINT),
            Self::Bria => settings.complete_url(api_base, bria::ENDPOINT),
            Self::Flux(profile) => settings.complete_url(api_base, profile.endpoint()),
            Self::Bytedance(bytedance) => settings.complete_url(api_base, bytedance.endpoint()),
            Self::IdeogramV3 => settings.complete_url(api_base, ideogram::GENERATION_ENDPOINT),
            Self::StableDiffusion => stable_diffusion::complete_url(settings, api_base, model),
            Self::Generic => settings.complete_url(api_base, ""),
        }
    }
}
