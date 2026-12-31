use std::num::TryFromIntError;
use std::sync::{Mutex, PoisonError};

use betterlite_context::media_config_selection::image_edit::ImageEditConfigTag;
use betterlite_core::api::image_edit_call::call::ImageEditStep;
use betterlite_core::api::image_edit_call::error::{ImageEditError, ProviderFailure};
use betterlite_core::api::image_edit_call::send::{ImageEditProvider, ImageEditSendRequest};
use betterlite_core::api::image_input_options::options::ImageEditOptionalRequestParams;
use betterlite_core::api::image_input_options::selection::{
    ImageEditProviderConfig, ImageInputOptionsError, OptionalParamsPolicy,
    optional_params_image_edit,
};
use betterlite_core::operation::image_edit::ImageEditResult;
use betterlite_core::operation::image_generation::ImageGenerationResult;
use betterlite_models::call_helpers::headers::set_provider_response_headers;
use betterlite_openai::api::image_contracts::records::{
    ImageFiles, ImageHeaders, ImageParams, ImageResponse,
};
use betterlite_openai::openrouter_chat::error::OpenRouterError;
use betterlite_openai::openrouter_image::edit::{
    SourceImage, complete_url, request_body, transform_response, validate_environment,
};
use betterlite_openai::openrouter_image::shared::{ImageConfigError, SUPPORTED_PARAMS};
use betterlite_provider::api::image_contracts::edit::{
    BaseImageEditConfig, ImageEditEnvironment, ImageEditReply, ImageEditRequest,
};
use betterlite_provider::api::image_contracts::error::ImageContractError;
use betterlite_provider::gateway_provider_dispatch::images::{
    ImageConfig, ImageTag, openrouter_config,
};
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};

use super::super::ImageCalls;
use super::super::operations::answer::generated;
use super::super::operations::seam::{openrouter_secrets, with_hidden_params};
use super::handler::{OwnedEdit, handled};

// OpenRouterImageEditConfig through B2451's handler: one JSON chat request carrying every upload, its reply's cost kept for the route
pub(super) struct OpenRouterEdits<'call> {
    pub(super) calls: &'call ImageCalls,
    pub(super) kept: &'call Mutex<Option<ImageEditResult>>,
}

impl ImageEditProvider for OpenRouterEdits<'_> {
    fn supported_openai_params(&self, _model: &str) -> Vec<String> {
        Vec::from(SUPPORTED_PARAMS.map(str::to_owned))
    }

    fn use_multipart_form_data(&self) -> bool {
        false
    }

    fn map_edit_options(
        &self,
        options: &ImageEditOptionalRequestParams,
        model: &str,
        policy: &OptionalParamsPolicy,
    ) -> Result<ImageParams, ImageEditError> {
        optional_params_image_edit(&OpenRouterOptions, model, options, policy)
            .map_err(ImageEditError::from)
    }

    // the handler carries one image, so the chat body takes every upload before the send
    fn send(&self, request: ImageEditSendRequest<'_>) -> Result<ImageEditStep<'_>, ImageEditError> {
        let edit = OwnedEdit::new(&request, None);
        let mut images: Vec<Option<SourceImage<'_>>> = request
            .images
            .iter()
            .map(|file| Some(SourceImage::Bytes(file.content.as_slice())))
            .collect();
        let (body, _files) = request_body(
            request.model,
            request.prompt,
            &mut images,
            request.optional_params,
        )
        .map_err(|error| ImageEditError::from(OpenRouterEditError::Config(error)))?;
        Ok(ImageEditStep::Pending(Box::pin(async move {
            let (auth, url) = self
                .environment(&edit)
                .await
                .map_err(ImageEditError::from)?;
            let config = OpenRouterEdit {
                body,
                auth,
                url,
                kept: self.kept,
                clock: self.calls.executor.clock,
            };
            handled(self.calls, &config, &edit).await
        })))
    }
}

impl OpenRouterEdits<'_> {
    // validate_environment raises without the call's key, litellm.api_key or OPENROUTER_API_KEY, before get_complete_url reads OPENROUTER_API_BASE
    async fn environment(
        &self,
        edit: &OwnedEdit,
    ) -> Result<(ImageHeaders, String), OpenRouterEditError> {
        let setup = &self.calls.generation;
        let base = edit.api_base.as_deref();
        let (global_key, found) = openrouter_secrets(setup, edit.api_key.as_ref(), base).await?;
        let auth = validate_environment(
            ImageHeaders::new(),
            edit.api_key.as_ref(),
            global_key,
            found.key.as_ref(),
        )?;
        let found_base = found.base.as_ref().map(SecretString::expose_secret);
        Ok((auth, complete_url(base, found_base)))
    }
}

// OpenRouterImageEditConfig.map_openai_params over the config the OpenRouter arm builds for the model
struct OpenRouterOptions;

impl ImageEditProviderConfig for OpenRouterOptions {
    type Error = OpenRouterEditError;
    type Mapped = ImageParams;

    fn supported_openai_params(&self, _model: &str) -> Vec<String> {
        Vec::from(SUPPORTED_PARAMS.map(str::to_owned))
    }

    fn map_openai_params(
        &self,
        options: &ImageEditOptionalRequestParams,
        model: &str,
        _drop_params: bool,
    ) -> Result<ImageParams, OpenRouterEditError> {
        let tag = ImageEditConfigTag::OpenRouter(model.to_owned());
        let Some(ImageConfig::Edit(config)) = openrouter_config(&ImageTag::Edit(&tag)) else {
            return Err(OpenRouterEditError::Edit(
                ImageEditError::UnsupportedConfig {
                    provider: String::from("openrouter"),
                },
            ));
        };
        let given: ImageParams = serde_json::to_value(options).and_then(serde_json::from_value)?;
        Ok(config.map_params(&given)?)
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum OpenRouterEditError {
    #[error(transparent)]
    Contract(#[from] ImageContractError),
    #[error(transparent)]
    Reply(#[from] OpenRouterError),
    #[error(transparent)]
    Edit(#[from] ImageEditError),
    #[error("the clock's {0} seconds do not fit a timestamp")]
    Clock(u64, #[source] TryFromIntError),
    #[error(transparent)]
    Secret(#[from] SecretLookupError),
    #[error(transparent)]
    Config(#[from] ImageConfigError),
    #[error(transparent)]
    Options(#[from] ImageInputOptionsError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

// OpenRouterException keeps the status the transform set, a 500 for a reply it could not convert
impl From<OpenRouterEditError> for ImageEditError {
    fn from(failure: OpenRouterEditError) -> Self {
        match failure {
            OpenRouterEditError::Edit(edit) => edit,
            OpenRouterEditError::Reply(error) => Self::Provider(ProviderFailure {
                status_code: u16::try_from(error.status_code).unwrap_or(500),
                message: error.message,
                status_code_is_synthesized: false,
            }),
            OpenRouterEditError::Options(error) => Self::Options(error),
            OpenRouterEditError::Json(error) => Self::Json(error),
            // ImageEditError holds no source for these, so the client reads their text as str(e)
            OpenRouterEditError::Contract(_)
            | OpenRouterEditError::Clock(..)
            | OpenRouterEditError::Secret(_)
            | OpenRouterEditError::Config(_) => Self::Raised(failure.to_string()),
        }
    }
}

// the body, Authorization and URL OpenRouterImageEditConfig built before the handler ran
pub(super) struct OpenRouterEdit<'call> {
    pub(super) body: ImageParams,
    pub(super) auth: ImageHeaders,
    pub(super) url: String,
    pub(super) kept: &'call Mutex<Option<ImageEditResult>>,
    // ChatExecutor's clock, in Unix seconds
    pub(super) clock: fn() -> u64,
}

impl BaseImageEditConfig for OpenRouterEdit<'_> {
    type Error = OpenRouterEditError;

    fn get_supported_openai_params(&self, _model: &str) -> Vec<String> {
        Vec::from(SUPPORTED_PARAMS.map(str::to_owned))
    }

    // B999 ran OpenRouterOptions before the send, and the handler never maps again
    fn map_openai_params(
        &self,
        image_edit_optional_params: &ImageParams,
        _model: &str,
        _drop_params: bool,
    ) -> ImageParams {
        image_edit_optional_params.clone()
    }

    fn transform_image_edit_request(
        &self,
        _request: ImageEditRequest<'_>,
    ) -> Result<(ImageParams, ImageFiles), OpenRouterEditError> {
        Ok((self.body.clone(), ImageFiles::new()))
    }

    fn transform_image_edit_response(
        &self,
        reply: ImageEditReply<'_>,
    ) -> Result<ImageResponse, OpenRouterEditError> {
        let seconds = (self.clock)();
        let created =
            i64::try_from(seconds).map_err(|source| OpenRouterEditError::Clock(seconds, source))?;
        let (response, mut hidden) = transform_response(reply.raw_response, created, reply.model)?;
        // async_image_edit_handler lays the reply's headers under the transform's, so the reported cost wins a collision
        let upstream: IndexMap<String, String> =
            reply.raw_response.headers.clone().into_iter().collect();
        hidden.additional_headers =
            set_provider_response_headers(&hidden.additional_headers, &upstream).additional_headers;
        let params = serde_json::to_value(&hidden).and_then(serde_json::from_value)?;
        let answer = generated(response.clone())
            .map_err(|failure| ImageEditError::Raised(failure.message))?;
        let ImageGenerationResult { reply: image, body } = with_hidden_params(answer, params);
        *self.kept.lock().unwrap_or_else(PoisonError::into_inner) =
            Some(ImageEditResult { reply: image, body });
        Ok(response)
    }

    fn validate_environment(&self, request: ImageEditEnvironment<'_>) -> ImageHeaders {
        let mut headers = request.headers.clone();
        headers.extend(self.auth.clone());
        headers
    }

    fn get_complete_url(
        &self,
        _model: &str,
        _api_base: Option<&str>,
        _litellm_params: &ImageParams,
    ) -> Result<String, OpenRouterEditError> {
        Ok(self.url.clone())
    }

    fn use_multipart_form_data(&self) -> bool {
        false
    }
}
