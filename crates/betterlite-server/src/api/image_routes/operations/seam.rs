use std::sync::{Arc, Mutex, PoisonError};

use betterlite_azure::credentials::source::CallableTokenProvider;
use betterlite_context::media_config_selection::image_generation::{
    ImageGenerationConfigTag, select_image_generation,
};
use betterlite_context::non_default_params::mapper::OptionalParamsMapper;
use betterlite_core::api::image_generation_call::error::{
    ImageGenerationException, provider_failure,
};
use betterlite_core::api::image_generation_call::operations::{
    Branch, BranchAnswer, EntraRequest, FoundryAuthRequest, Headers, ImageGenerationOperations,
};
use betterlite_core::api::image_generation_call::plan::ImageGenerationAnswer;
use betterlite_core::operation::image_generation::{ImageGenerationResult, ImageRouteFailure};
use betterlite_error::dispatch::RawException;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::ProviderIdentity;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;

use super::super::{ImageCalls, error};
use super::answer::generated;
use super::mapper::RouteMapper;
use super::{generic, openai};

// B998's operations for one route call; the OpenAI arm's own reply and raw body wait here for the route's answer
pub(super) struct RouteImageOperations<'call> {
    pub(super) calls: &'call ImageCalls,
    pub(super) secrets: &'call LiveSecrets,
    pub(super) prompt_override: Option<Json>,
    pub(super) kept: Mutex<Option<ImageGenerationResult>>,
}

impl RouteImageOperations<'_> {
    // the route answers the SDK's own body when the OpenAI arm ran, and B998's response for every other arm
    pub(super) fn finish(
        &self,
        answer: Result<ImageGenerationAnswer, ImageGenerationException>,
    ) -> Result<ImageGenerationResult, ImageRouteFailure> {
        let kept = self
            .kept
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        match (answer, kept) {
            (Ok(_answer), Some(result)) => Ok(result),
            (Ok(answer), None) => generated(answer.response),
            (Err(ImageGenerationException::Mapped { class, message }), _kept) => Err(
                error::provider_failure(class.metadata().status_code, message),
            ),
            (Err(ImageGenerationException::UnknownProvider { message }), _kept) => {
                Err(error::provider_failure(400, message))
            }
        }
    }
}

// B998's raise for a branch whose send is not wired into the route yet; its owner task replaces the answer
pub(super) fn unwired(provider: &str, model: Option<&str>) -> Box<RawException> {
    let message = format!("image generation for {provider} is not available on this route yet");
    Box::new(provider_failure(
        400,
        &message,
        model.unwrap_or_default(),
        provider,
        "BadRequestError",
    ))
}

impl ImageGenerationOperations for RouteImageOperations<'_> {
    // ProviderConfigManager's answer, kept only for the tags whose send arm the route has
    fn generation_config(
        &self,
        model: Option<&str>,
        provider: &ProviderIdentity,
    ) -> Option<ImageGenerationConfigTag> {
        let ProviderIdentity::Known(id) = provider else {
            return None;
        };
        let tag = select_image_generation(model.unwrap_or_default(), *id)?;
        RouteMapper::for_tag(&tag).map(|_mapper| tag)
    }

    fn options_mapper(
        &self,
        config: &ImageGenerationConfigTag,
    ) -> Option<Box<dyn OptionalParamsMapper + '_>> {
        let mapper: Box<dyn OptionalParamsMapper> = Box::new(RouteMapper::for_tag(config)?);
        Some(mapper)
    }

    fn bedrock_mapper(&self) -> Option<&dyn OptionalParamsMapper> {
        None
    }

    fn entra_token_provider(
        &self,
        _request: EntraRequest<'_>,
    ) -> Option<Arc<dyn CallableTokenProvider>> {
        None
    }

    fn foundry_auth_headers(
        &self,
        _request: FoundryAuthRequest<'_>,
    ) -> Result<Headers, Box<RawException>> {
        Err(unwired("azure_ai", None))
    }

    async fn send(
        &self,
        branch: Branch<'_>,
        _logging: &mut LoggingState,
    ) -> Result<BranchAnswer, Box<RawException>> {
        match branch {
            Branch::OpenAi(request) => openai::send(self, &request).await,
            Branch::Generic(request) => generic::send(self, &request).await,
            Branch::Azure(request) => Err(unwired("azure", request.model)),
            Branch::Foundry(request) => Err(unwired("azure_ai", request.model)),
            Branch::Bedrock(request) => Err(unwired("bedrock", request.model)),
            Branch::BlackForestLabs(request) => {
                Err(unwired("black_forest_labs", Some(request.model)))
            }
            Branch::Custom(request) => Err(unwired(request.provider, request.model)),
        }
    }
}
