use betterlite_models::catalog::ModelCatalog;
use betterlite_openai::api::image_contracts::records::ImageParams;

use crate::api::fal::bytedance::{BytedanceModel, MAPPING_PROFILE};
use crate::api::fal::flux::{FluxError, FluxProfile};
use crate::api::fal::images::error::FalImageError;
use crate::api::fal::images::params::GENERIC_OPENAI_PARAMS;
use crate::api::fal::images::params::map_openai_params as generic_params;
use crate::api::fal::images::settings::FalImageSettings;
use crate::api::fal::{bria, gpt_image, ideogram, imagen, nano_banana, recraft, stable_diffusion};

pub(crate) mod fal_artifact_text;
pub mod native;
mod tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    Gpt,
    Nano,
    Imagen,
    Recraft,
    Bria,
    Flux(FluxProfile),
    Bytedance(BytedanceModel),
    Ideogram,
    Stable,
    Generic,
}

#[derive(Clone, Copy)]
pub struct Mapping<'model> {
    pub model: &'model str,
    pub drop_params: bool,
    pub catalog: &'model ModelCatalog,
}

impl Profile {
    #[must_use]
    pub fn select(model: &str) -> Self {
        let lower = model.to_lowercase();
        let pro = if lower.contains("ultra") {
            FluxProfile::Ultra
        } else {
            FluxProfile::ProV11
        };
        // First matching family wins even when another name occurs earlier in the path.
        [
            ("gpt-image-2", Self::Gpt),
            ("nano-banana", Self::Nano),
            ("gemini-25-flash-image", Self::Nano),
            ("imagen4", Self::Imagen),
            ("imagen-4", Self::Imagen),
            ("recraft", Self::Recraft),
            ("bria", Self::Bria),
            ("flux-pro", Self::Flux(pro)),
            ("flux/dev", Self::Flux(FluxProfile::Dev)),
            ("flux-dev", Self::Flux(FluxProfile::Dev)),
            ("schnell", Self::Flux(FluxProfile::Schnell)),
            (
                "bytedance/seedream",
                Self::Bytedance(BytedanceModel::SeedreamV3),
            ),
            (
                "bytedance/dreamina",
                Self::Bytedance(BytedanceModel::DreaminaV31),
            ),
            ("ideogram", Self::Ideogram),
            ("stable-diffusion", Self::Stable),
        ]
        .into_iter()
        .find_map(|(name, profile)| lower.contains(name).then_some(profile))
        .unwrap_or(Self::Generic)
    }

    #[must_use]
    pub const fn supported(self) -> &'static [&'static str] {
        if matches!(self, Self::Gpt) {
            &gpt_image::GPT_OPENAI_PARAMS
        } else {
            &GENERIC_OPENAI_PARAMS
        }
    }

    #[must_use]
    pub fn url(self, settings: &FalImageSettings, base: Option<&str>, model: &str) -> String {
        let endpoint = match self {
            Self::Gpt => return gpt_image::complete_url(settings, base, model),
            Self::Nano => return settings.complete_url(base, &nano_banana::endpoint(model)),
            Self::Stable => return stable_diffusion::complete_url(settings, base, model),
            Self::Imagen => imagen::ENDPOINT,
            Self::Recraft => recraft::ENDPOINT,
            Self::Bria => bria::ENDPOINT,
            Self::Flux(profile) => profile.endpoint(),
            Self::Bytedance(profile) => profile.endpoint(),
            Self::Ideogram => ideogram::GENERATION_ENDPOINT,
            Self::Generic => "",
        };
        settings.complete_url(base, endpoint)
    }

    pub fn map_openai_params(
        self,
        input: &ImageParams,
        out: ImageParams,
        Mapping {
            model,
            drop_params,
            catalog,
        }: Mapping<'_>,
    ) -> Result<ImageParams, MappingError> {
        Ok(match self {
            Self::Gpt => {
                gpt_image::params::map_openai_params(input, out, model, drop_params, catalog)?
            }
            Self::Ideogram => ideogram::params::map_openai_params(input, out, model, drop_params)?,
            Self::Stable => {
                stable_diffusion::params::map_openai_params(input, out, model, drop_params)?
            }
            Self::Flux(profile) => profile.map_openai_params(input, out, model, drop_params)?,
            Self::Bytedance(_) => {
                MAPPING_PROFILE.map_openai_params(input, out, model, drop_params)?
            }
            Self::Nano => nano_banana::map_openai_params(input, out, model, drop_params)?,
            Self::Imagen => imagen::map_openai_params(input, out, model, drop_params)?,
            Self::Recraft => recraft::map_openai_params(input, out, model, drop_params)?,
            Self::Bria => bria::map_openai_params(input, out, model, drop_params)?,
            Self::Generic => generic_params(input, out, model, drop_params)?,
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum MappingError {
    #[error(transparent)]
    Image(#[from] FalImageError),
    #[error(transparent)]
    Flux(#[from] FluxError),
    #[error(transparent)]
    Ideogram(#[from] ideogram::error::IdeogramError),
    #[error(transparent)]
    Stable(#[from] stable_diffusion::error::StableDiffusionError),
}
