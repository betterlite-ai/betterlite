use std::sync::{Mutex, PoisonError};

use betterlite_context::media_config_selection::image_edit::ImageEditConfigTag;
use betterlite_core::api::image_edit_call::call::ImageEditStep;
use betterlite_core::api::image_edit_call::error::{ImageEditError, ProviderFailure};
use betterlite_core::api::image_edit_call::send::{ImageEditProvider, ImageEditSendRequest};
use betterlite_core::api::image_input_options::options::ImageEditOptionalRequestParams;
use betterlite_core::api::image_input_options::selection::{
    ImageEditProviderConfig, OptionalParamsPolicy, optional_params_image_edit,
};
use betterlite_core::operation::image_edit::ImageEditResult;
use betterlite_core::operation::image_generation::ImageGenerationResult;
use betterlite_openai::api::image_contracts::records::{
    ImageFiles, ImageHeaders, ImageParams, ImageResponse,
};
use betterlite_openai::openrouter_chat::error::OpenRouterError;
use betterlite_openai::openrouter_image::edit::{
    MULTIPART_FORM_DATA, SourceImage, complete_url, request_body, transform_response,
    validate_environment,
};
use betterlite_openai::openrouter_image::shared::{SUPPORTED_PARAMS, resolved_key};
use betterlite_provider::api::image_contracts::edit::{
    BaseImageEditConfig, ImageEditEnvironment, ImageEditReply, ImageEditRequest,
};
use betterlite_provider::api::image_contracts::error::ImageContractError;
use betterlite_provider::gateway_provider_dispatch::images::{
    ImageConfig, ImageTag, openrouter_config,
};
use secrecy::{ExposeSecret as _, SecretString};

use super::super::ImageCalls;
use super::super::operations::answer::generated;
use super::super::operations::seam::{SecretNames, config_secrets, with_hidden_params};
use super::super::success::now_seconds;
use super::handler::{OwnedEdit, handled};

const SECRETS: SecretNames<'static> = SecretNames {
    keys: &["OPENROUTER_API_KEY"],
    base: "OPENROUTER_API_BASE",
};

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
        MULTIPART_FORM_DATA
    }

    fn map_edit_options(
        &self,
        options: &ImageEditOptionalRequestParams,
        model: &str,
        policy: &OptionalParamsPolicy,
    ) -> Result<ImageParams, ImageEditError> {
        optional_params_image_edit(&OpenRouterOptions, model, options, policy)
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
        .map_err(|error| ImageEditError::Raised(error.to_string()))?;
        Ok(ImageEditStep::Pending(Box::pin(async move {
            let (auth, url) = self.environment(&edit).await?;
            let config = OpenRouterEdit {
                body,
                auth,
                url,
                kept: self.kept,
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
    ) -> Result<(ImageHeaders, String), ImageEditError> {
        let setup = &self.calls.generation;
        let global_key = setup.edit_settings.api_key.as_ref();
        let own_key = resolved_key([edit.api_key.as_ref(), global_key, None]);
        let found = config_secrets(&setup.secrets, &SECRETS, own_key, edit.api_base.as_deref())
            .await
            .map_err(|source| ImageEditError::Raised(source.to_string()))?;
        let auth = validate_environment(
            ImageHeaders::new(),
            edit.api_key.as_ref(),
            global_key,
            found.key.as_ref(),
        )
        .map_err(|error| ImageEditError::Raised(error.to_string()))?;
        let base = found.base.as_ref().map(SecretString::expose_secret);
        Ok((auth, complete_url(edit.api_base.as_deref(), base)))
    }
}

// OpenRouterImageEditConfig.map_openai_params over the config the OpenRouter arm builds for the model
struct OpenRouterOptions;

impl ImageEditProviderConfig for OpenRouterOptions {
    type Error = ImageEditError;
    type Mapped = ImageParams;

    fn supported_openai_params(&self, _model: &str) -> Vec<String> {
        Vec::from(SUPPORTED_PARAMS.map(str::to_owned))
    }

    fn map_openai_params(
        &self,
        options: &ImageEditOptionalRequestParams,
        model: &str,
        _drop_params: bool,
    ) -> Result<ImageParams, ImageEditError> {
        let tag = ImageEditConfigTag::OpenRouter(model.to_owned());
        let Some(ImageConfig::Edit(config)) = openrouter_config(&ImageTag::Edit(&tag)) else {
            return Err(ImageEditError::UnsupportedConfig {
                provider: String::from("openrouter"),
            });
        };
        let given: ImageParams = serde_json::to_value(options).and_then(serde_json::from_value)?;
        config
            .map_params(&given)
            .map_err(|error| ImageEditError::Raised(error.to_string()))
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
            OpenRouterEditError::Contract(_) => Self::Raised(failure.to_string()),
        }
    }
}

// the body, Authorization and URL OpenRouterImageEditConfig built before the handler ran
struct OpenRouterEdit<'call> {
    body: ImageParams,
    auth: ImageHeaders,
    url: String,
    kept: &'call Mutex<Option<ImageEditResult>>,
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
        let (response, hidden) =
            transform_response(reply.raw_response, now_seconds(), reply.model)?;
        let params = serde_json::to_value(&hidden)
            .and_then(serde_json::from_value)
            .map_err(ImageEditError::Json)?;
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
        MULTIPART_FORM_DATA
    }
}
