use std::error::Error;

use betterlite_context::media_config_selection::image_generation::ImageGenerationConfigTag;
use betterlite_context::non_default_params::Params;
use betterlite_context::non_default_params::error::MapperError;
use betterlite_context::non_default_params::mapper::OptionalParamsMapper;
use betterlite_openai::dashscope_image::params as dashscope;
use betterlite_openai::image_generation::family::{
    ImageFamily, map_openai_params as map_family_params, select_image_family,
};
use betterlite_openai::modelscope_image::params as modelscope;
use serde::Serialize;
use serde::de::DeserializeOwned;

// The config classes whose map_openai_params the route's wired tags run, each over its existing port
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RouteMapper {
    OpenAi(ImageFamily),
    ModelScope,
    Dashscope,
}

impl RouteMapper {
    // a tag outside these three has no send arm on the route yet, so it has no mapper either
    pub(super) fn for_tag(tag: &ImageGenerationConfigTag) -> Option<Self> {
        match tag {
            ImageGenerationConfigTag::OpenAi(model) => {
                Some(Self::OpenAi(select_image_family(model)))
            }
            ImageGenerationConfigTag::ModelScope(_model) => Some(Self::ModelScope),
            ImageGenerationConfigTag::DashscopeFamily(_brand) => Some(Self::Dashscope),
            ImageGenerationConfigTag::Azure(_)
            | ImageGenerationConfigTag::AzureAi(_)
            | ImageGenerationConfigTag::Xinference(_)
            | ImageGenerationConfigTag::Recraft(_)
            | ImageGenerationConfigTag::Aiml(_)
            | ImageGenerationConfigTag::CometApi(_)
            | ImageGenerationConfigTag::Gemini(_)
            | ImageGenerationConfigTag::LiteLlmProxy
            | ImageGenerationConfigTag::FalAi(_)
            | ImageGenerationConfigTag::Stability(_)
            | ImageGenerationConfigTag::RunwayMl(_)
            | ImageGenerationConfigTag::BlackForestLabs(_)
            | ImageGenerationConfigTag::VertexAi(_)
            | ImageGenerationConfigTag::OpenRouter(_)
            | ImageGenerationConfigTag::EdenAi => None,
        }
    }
}

impl OptionalParamsMapper for RouteMapper {
    fn supported_openai_params(&self, _model: &str) -> Vec<String> {
        let names: &[&str] = match self {
            Self::OpenAi(family) => family.supported_params(),
            Self::ModelScope => &modelscope::SUPPORTED_OPENAI_PARAMS,
            Self::Dashscope => &dashscope::SUPPORTED_OPENAI_PARAMS,
        };
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    fn map_openai_params(
        &self,
        non_default_params: &Params,
        optional_params: Params,
        model: &str,
        drop_params: bool,
    ) -> Result<Params, MapperError> {
        match self {
            Self::OpenAi(family) => {
                let mut mapped = converted(&optional_params)?;
                map_family_params(
                    *family,
                    model,
                    &converted(non_default_params)?,
                    &mut mapped,
                    drop_params,
                )
                .map_err(|source| refused(&source))?;
                converted(&mapped)
            }
            Self::ModelScope => {
                let mut mapped = converted(&optional_params)?;
                modelscope::map_openai_params(
                    &converted(non_default_params)?,
                    &mut mapped,
                    model,
                    drop_params,
                )
                .map_err(|source| refused(&source))?;
                converted(&mapped)
            }
            // DashScope answers only the entries it mapped, not the optional params merged with them
            Self::Dashscope => {
                let mapped = dashscope::map_openai_params(
                    &converted(non_default_params)?,
                    &converted(&optional_params)?,
                )
                .map_err(|source| refused(&source))?;
                converted(&mapped)
            }
        }
    }
}

// the context crate's params and the ports' params are two JSON trees of the same shape
fn converted<Target, Source>(value: &Source) -> Result<Target, MapperError>
where
    Target: DeserializeOwned,
    Source: Serialize,
{
    serde_json::to_value(value)
        .and_then(serde_json::from_value)
        .map_err(|source| MapperError {
            status_code: 500,
            message: source.to_string(),
        })
}

// LiteLLM raises these as UnsupportedParamsError, a 400
fn refused<Failure>(source: &Failure) -> MapperError
where
    Failure: Error,
{
    MapperError {
        status_code: 400,
        message: source.to_string(),
    }
}
