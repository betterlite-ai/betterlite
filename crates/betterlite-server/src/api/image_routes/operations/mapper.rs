use std::error::Error;

use betterlite_azure::images::selection::image_config as azure_image_config;
use betterlite_bedrock::image_models::family::{Family, select_family};
use betterlite_bedrock::image_models::{nova, stability1, stability3, titan};
use betterlite_config::sections::compatible_image_credentials::Host;
use betterlite_context::media_config_selection::image_generation::ImageGenerationConfigTag;
use betterlite_context::non_default_params::Params;
use betterlite_context::non_default_params::error::MapperError;
use betterlite_context::non_default_params::mapper::OptionalParamsMapper;
use betterlite_core::api::image_generation_call::call::GenericParams;
use betterlite_core::api::media_providers::{Mapping, Profile};
use betterlite_core::api::runway::images::{
    SUPPORTED_OPENAI_PARAMS as RUNWAY_PARAMS, params as runway,
};
use betterlite_core::api::stability::generation::StabilityImageGenerationConfig;
use betterlite_core::operation::image_generation::ImageRouteFailure;
use betterlite_foundry::image_generation::config::FoundryImageConfig;
use betterlite_foundry::image_generation::flux::supported_params as flux_supported_params;
use betterlite_foundry::image_generation::params::map_openai_params as map_flux_params;
use betterlite_foundry::mai_images::params as mai;
use betterlite_models::{decisions::Json, source::CatalogStore};
use betterlite_openai::api::image_contracts::records::ImageParams;
use betterlite_openai::compatible_wire::header_map;
use betterlite_openai::dashscope_image::params as dashscope;
use betterlite_openai::edenai_image;
use betterlite_openai::image_generation::family::{
    ImageFamily, map_openai_params as map_family_params, select_image_family,
};
use betterlite_openai::modelscope_image::params as modelscope;
// ast-grep-ignore: no-long-names
use betterlite_openai::openrouter_image::generation::OpenRouterImageGenerationConfig as OpenRouterConfig;
use betterlite_provider::gateway_provider_dispatch::images::{
    ImageConfig, ImageTag, openrouter_config,
};
use betterlite_vertex::studio_image_edit::options::SUPPORTED_OPENAI_PARAMS;
use http::HeaderMap;
use serde::{Serialize, de::DeserializeOwned};

use self::media::MediaMapper;
use super::super::{ImageCalls, edit::EDIT_OPTIONS, error};

mod media;

// The config classes whose map_openai_params the route's wired tags run, each over its existing port
pub(super) enum RouteMapper<'store> {
    OpenAi(ImageFamily),
    EdenAi,
    ModelScope,
    Dashscope,
    Stability,
    // AzureFoundryFluxImageGenerationConfig, which maps a FLUX 2 model its own way and any other like GPT image
    FoundryFlux,
    // AzureFoundryMAIImageGenerationConfig, which the Azure and the Azure AI selectors both answer for a MAI model
    Mai,
    Runway,
    Fal(Profile, &'store CatalogStore),
    // BedrockImageGeneration.get_config_class: Titan, Nova Canvas, Stability 3 or Stability by the model name
    Bedrock,
    Media(&'static MediaMapper),
    OpenRouter(OpenRouterConfig),
}

impl<'store> RouteMapper<'store> {
    // a tag without a mapper here has no send arm on the route yet
    pub(super) fn for_tag(
        tag: &ImageGenerationConfigTag,
        store: &'store CatalogStore,
    ) -> Option<Self> {
        match tag {
            ImageGenerationConfigTag::OpenAi(model) => {
                Some(Self::OpenAi(select_image_family(model)))
            }
            // get_azure_image_generation_config: the Azure classes subclass the OpenAI ones, except MAI
            ImageGenerationConfigTag::Azure(model) => Some(
                azure_image_config(Some(model))
                    .family()
                    .map_or(Self::Mai, Self::OpenAi),
            ),
            ImageGenerationConfigTag::AzureAi(model) => {
                Some(Self::foundry(FoundryImageConfig::select(model)))
            }
            ImageGenerationConfigTag::ModelScope(_model) => Some(Self::ModelScope),
            ImageGenerationConfigTag::DashscopeFamily(_brand) => Some(Self::Dashscope),
            ImageGenerationConfigTag::Stability(_model) => Some(Self::Stability),
            ImageGenerationConfigTag::RunwayMl(_model) => Some(Self::Runway),
            ImageGenerationConfigTag::FalAi(model) => {
                Some(Self::Fal(Profile::select(model), store))
            }
            ImageGenerationConfigTag::Recraft(_model) => Some(Self::Media(&MediaMapper::Recraft)),
            ImageGenerationConfigTag::BlackForestLabs(_model) => {
                Some(Self::Media(&MediaMapper::BlackForestLabs))
            }
            ImageGenerationConfigTag::Xinference(_model) => {
                Some(Self::Media(&MediaMapper::Xinference))
            }
            ImageGenerationConfigTag::Aiml(_model) => {
                Some(Self::Media(&MediaMapper::Compatible(Host::Aiml)))
            }
            ImageGenerationConfigTag::CometApi(_model) => {
                Some(Self::Media(&MediaMapper::Compatible(Host::CometApi)))
            }
            ImageGenerationConfigTag::EdenAi => Some(Self::EdenAi),
            ImageGenerationConfigTag::OpenRouter(_model) => {
                match openrouter_config(&ImageTag::Generation(tag)) {
                    Some(ImageConfig::Generation(config)) => Some(Self::OpenRouter(config)),
                    Some(ImageConfig::Edit(_)) | None => None,
                }
            }
            ImageGenerationConfigTag::Gemini(_)
            | ImageGenerationConfigTag::LiteLlmProxy
            | ImageGenerationConfigTag::VertexAi(_) => None,
        }
    }

    // get_azure_ai_image_generation_config: the Azure selector with a FLUX class before the GPT image default
    const fn foundry(config: FoundryImageConfig) -> Self {
        match config {
            FoundryImageConfig::DallE2 => Self::OpenAi(ImageFamily::DallE2),
            FoundryImageConfig::DallE3 => Self::OpenAi(ImageFamily::DallE3),
            FoundryImageConfig::GptImage => Self::OpenAi(ImageFamily::GptImage),
            FoundryImageConfig::Flux => Self::FoundryFlux,
            FoundryImageConfig::Mai => Self::Mai,
        }
    }
}

impl OptionalParamsMapper for RouteMapper<'_> {
    fn supported_openai_params(&self, model: &str) -> Vec<String> {
        let names: &[&str] = match self {
            Self::OpenAi(family) => family.supported_params(),
            Self::EdenAi => &edenai_image::SUPPORTED_PARAMS,
            Self::ModelScope => &modelscope::SUPPORTED_OPENAI_PARAMS,
            Self::Dashscope => &dashscope::SUPPORTED_OPENAI_PARAMS,
            Self::Stability => &StabilityImageGenerationConfig::SUPPORTED_OPENAI_PARAMS,
            Self::FoundryFlux => flux_supported_params(model),
            Self::Mai => &mai::SUPPORTED_OPENAI_PARAMS,
            Self::Runway => &RUNWAY_PARAMS,
            Self::Fal(profile, _) => profile.supported(),
            Self::Media(media) => media.supported_openai_params(model),
            Self::OpenRouter(config) => &config.supported_params,
            Self::Bedrock => match select_family(Some(model)) {
                Family::Titan => titan::SUPPORTED_OPENAI_PARAMS,
                Family::Nova => nova::SUPPORTED_OPENAI_PARAMS,
                Family::Stability1 => stability1::SUPPORTED_OPENAI_PARAMS,
                Family::Stability3 => stability3::SUPPORTED_OPENAI_PARAMS,
            },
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
        let optional = &optional_params;
        match self {
            Self::OpenAi(family) => merged(non_default_params, optional, |given, mut mapped| {
                map_family_params(*family, model, given, &mut mapped, drop_params).map(|()| mapped)
            }),
            Self::EdenAi => eden_params(non_default_params, optional),
            Self::ModelScope => merged(non_default_params, optional, |given, mut mapped| {
                modelscope::map_openai_params(given, &mut mapped, model, drop_params)
                    .map(|()| mapped)
            }),
            // DashScope answers only the entries it mapped, not the optional params merged with them
            Self::Dashscope => merged(non_default_params, optional, |given, mapped| {
                dashscope::map_openai_params(given, &mapped)
            }),
            Self::FoundryFlux => merged(non_default_params, optional, |given, mapped| {
                map_flux_params(given, &mapped, model, drop_params)
            }),
            Self::Stability => merged(non_default_params, optional, |given, mapped| {
                StabilityImageGenerationConfig::map_openai_params(given, mapped, model, drop_params)
            }),
            Self::Mai => merged(non_default_params, optional, |given, mapped| {
                mai::map_openai_params(given, mapped, model, drop_params)
            }),
            Self::Runway => merged(non_default_params, optional, |given, mapped| {
                runway::map_openai_params(given, mapped, model, drop_params)
            }),
            Self::Fal(profile, store) => merged(non_default_params, optional, |given, mapped| {
                let snapshot = store.load();
                let context = Mapping {
                    model,
                    drop_params,
                    catalog: &snapshot.catalog,
                };
                profile.map_openai_params(given, mapped, context)
            }),
            Self::Media(media) => {
                media.map_openai_params(non_default_params, optional, model, drop_params)
            }
            Self::OpenRouter(config) => merged(non_default_params, optional, |given, mapped| {
                config.map_params(given, mapped, drop_params)
            }),
            Self::Bedrock => bedrock_params(non_default_params, optional, model),
        }
    }
}

fn eden_params(given: &Params, optional: &Params) -> Result<Params, MapperError> {
    let non_default = converted(given)?;
    let existing = converted(optional)?;
    converted(&edenai_image::map_openai_params(&non_default, &existing))
}

// one config's map_openai_params over its own params type, its failure raised as LiteLLM's UnsupportedParamsError
fn merged<Map, Failure, Mapping>(
    non_default_params: &Params,
    optional_params: &Params,
    mapping: Mapping,
) -> Result<Params, MapperError>
where
    Map: Serialize + DeserializeOwned,
    Failure: Error,
    Mapping: FnOnce(&Map, Map) -> Result<Map, Failure>,
{
    let mapped = mapping(&converted(non_default_params)?, converted(optional_params)?)
        .map_err(|source| refused(&source))?;
    converted(&mapped)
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

// AmazonStability3Config maps no OpenAI parameter and answers the optional params as given
fn bedrock_params(given: &Params, optional: &Params, model: &str) -> Result<Params, MapperError> {
    match select_family(Some(model)) {
        Family::Titan => merged(given, optional, titan::map_openai_params),
        Family::Nova => merged(given, optional, nova::map_openai_params),
        Family::Stability1 => merged(given, optional, stability1::map_openai_params),
        Family::Stability3 => Ok(optional.clone()),
    }
}

impl ImageCalls {
    pub(in crate::api::image_routes) fn studio_options(
        &self,
        options: &ImageParams,
        has_mask: bool,
    ) -> Result<(ImageParams, HeaderMap), ImageRouteFailure> {
        let controls = GenericParams::read(options)
            .map_err(|source| error::provider_failure(400, source.to_string()))?;
        let drop = self.generation.drop_params || controls.drop_params == Some(true);
        let ignored = &controls.additional_drop_params;
        let dropped = |name: &str| ignored.iter().any(|key| key == name);
        let unsupported = |name: &str| {
            error::provider_failure(400, format!("Gemini edits do not support {name}"))
        };
        if has_mask && !drop && !dropped("mask") {
            return Err(unsupported("mask"));
        }
        let mut params = ImageParams::new();
        for (name, value) in options {
            if matches!(value, Json::Null) || dropped(name) {
                continue;
            }
            if SUPPORTED_OPENAI_PARAMS.contains(&name.as_str()) {
                params.insert(name.clone(), value.clone());
                continue;
            }
            if !drop && EDIT_OPTIONS.contains(&name.as_str()) {
                return Err(unsupported(name));
            }
        }
        let headers = header_map(&controls.merged_headers())
            .map_err(|source| error::provider_failure(400, source.to_string()))?;
        Ok((params, headers))
    }
}
