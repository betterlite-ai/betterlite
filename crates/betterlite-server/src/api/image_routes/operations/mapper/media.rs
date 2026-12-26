use betterlite_config::sections::compatible_image_credentials::Host;
use betterlite_context::non_default_params::Params;
use betterlite_context::non_default_params::error::MapperError;
use betterlite_context::non_default_params::mapper::OptionalParamsMapper;
use betterlite_core::api::bfl::generation::{
    SUPPORTED_OPENAI_PARAMS as BFL_PARAMS, map_openai_params as map_bfl_params,
};
use betterlite_core::api::media_providers::{FalImageConfig, FalMapping};
use betterlite_core::api::recraft::generation::RecraftImageGenerationConfig;
use betterlite_models::catalog::ModelCatalog;
use betterlite_openai::compatible_image_hosts::options as compatible;
use betterlite_openai::local_servers::xinference_image;

use super::merged;

// The media provider and self-hosted configs B046 composes, each over its existing port
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::api::image_routes::operations) enum MediaMapper {
    Recraft,
    BlackForestLabs,
    // XInferenceImageGenerationConfig, which maps the options in front of the OpenAI arm's send
    Xinference,
    // AimlImageGenerationConfig, or CometAPIImageGenerationConfig in front of the OpenAI arm's send
    Compatible(Host),
}

impl MediaMapper {
    pub(super) fn supported_openai_params(self, model: &str) -> &'static [&'static str] {
        match self {
            Self::Recraft => &RecraftImageGenerationConfig::SUPPORTED_OPENAI_PARAMS,
            Self::BlackForestLabs => &BFL_PARAMS,
            Self::Xinference => &xinference_image::SUPPORTED_PARAMS,
            Self::Compatible(host) => compatible::supported_params(host, model),
        }
    }

    pub(super) fn map_openai_params(
        self,
        non_default_params: &Params,
        optional_params: &Params,
        model: &str,
        drop_params: bool,
    ) -> Result<Params, MapperError> {
        match self {
            Self::Recraft => merged(non_default_params, optional_params, |given, mapped| {
                RecraftImageGenerationConfig::map_openai_params(given, mapped, model, drop_params)
            }),
            Self::BlackForestLabs => {
                merged(non_default_params, optional_params, |given, mapped| {
                    map_bfl_params(given, mapped, model, drop_params)
                })
            }
            Self::Xinference => merged(non_default_params, optional_params, |given, mut mapped| {
                xinference_image::map_openai_params(model, given, &mut mapped, drop_params)
                    .map(|()| mapped)
            }),
            Self::Compatible(host) => {
                merged(non_default_params, optional_params, |given, mut mapped| {
                    compatible::map_openai_params(host, given, &mut mapped, model, drop_params)
                        .map(|()| mapped)
                })
            }
        }
    }
}

// the Fal profile the model picked, over the bundled cost map that GPT Image 2's quality reads
pub(in crate::api::image_routes::operations) struct FalMapper<'catalog> {
    pub(in crate::api::image_routes::operations) config: FalImageConfig,
    pub(in crate::api::image_routes::operations) catalog: &'catalog ModelCatalog,
}

impl OptionalParamsMapper for FalMapper<'_> {
    fn supported_openai_params(&self, _model: &str) -> Vec<String> {
        let names = self.config.supported_openai_params();
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    fn map_openai_params(
        &self,
        non_default_params: &Params,
        optional_params: Params,
        model: &str,
        drop_params: bool,
    ) -> Result<Params, MapperError> {
        let call = FalMapping {
            model,
            drop_params,
            catalog: self.catalog,
        };
        merged(non_default_params, &optional_params, |given, mapped| {
            self.config.map_openai_params(given, mapped, call)
        })
    }
}
