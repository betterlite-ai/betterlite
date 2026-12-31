use std::num::TryFromIntError;
use std::sync::{Mutex, PoisonError};

use betterlite_context::media_config_selection::image_edit::ImageEditConfigTag;
use betterlite_core::api::image_edit_call::call::ImageEditStep;
use betterlite_core::api::image_edit_call::error::{
    ImageEditError, ImageEditException, ProviderFailure,
};
use betterlite_core::api::image_edit_call::send::{ImageEditProvider, ImageEditSendRequest};
use betterlite_core::api::image_input_options::options::ImageEditOptionalRequestParams;
use betterlite_core::api::image_input_options::selection::{
    ImageEditProviderConfig, OptionalParamsPolicy, optional_params_image_edit,
};
use betterlite_core::api::vector_store_http_write::error::ClientError;
use betterlite_core::operation::image_generation::ImageRouteFailure;
use betterlite_openai::api::image_contracts::records::{
    ImageFiles, ImageHeaders, ImageParams, ImageResponse,
};
use betterlite_openai::openrouter_chat::error::OpenRouterError;
use betterlite_openai::openrouter_image::edit::{
    SourceImage, complete_url, request_body, transform_response, validate_environment,
};
use betterlite_openai::openrouter_image::shared::{
    ImageConfigError, ImageHiddenParams, SUPPORTED_PARAMS,
};
use betterlite_provider::api::image_contracts::edit::{
    BaseImageEditConfig, ImageEditEnvironment, ImageEditReply, ImageEditRequest,
};
use betterlite_provider::api::image_contracts::error::ImageContractError;
use betterlite_provider::api::image_edit_http::error::{
    ImageEditHttpError as HttpError, RequestError,
};
use betterlite_provider::api::image_edit_http::service::ImageEditCall;
use betterlite_provider::gateway_provider_dispatch::images::{
    ImageConfig, ImageTag, openrouter_config,
};
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use secrecy::{ExposeSecret as _, SecretString};

use super::super::operations::seam::openrouter_secrets;
use super::super::{ImageCalls, error};
use super::handler::{OwnedEdit, duration};

pub(super) struct OpenRouterEdits<'call> {
    pub(super) calls: &'call ImageCalls,
    pub(super) outcome: Mutex<Result<ImageHiddenParams, EditFailure>>,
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
        optional_params_image_edit(self, model, options, policy)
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
        .map_err(|source| self.failed(EditFailure::Config(source)))?;
        Ok(ImageEditStep::Pending(Box::pin(self.submit(edit, body))))
    }
}

impl OpenRouterEdits<'_> {
    async fn submit(
        &self,
        edit: OwnedEdit,
        body: ImageParams,
    ) -> Result<ImageResponse, ImageEditError> {
        let (auth, url) = self
            .environment(&edit)
            .await
            .map_err(|source| self.failed(source))?;
        let config = OpenRouterEdit {
            body,
            auth,
            url,
            clock: self.calls.executor.clock,
            hidden: Mutex::new(ImageHiddenParams::default()),
        };
        let seconds = edit.timeout.ok_or_else(|| {
            ImageEditError::Invalid(String::from("the image edit handler needs a timeout"))
        })?;
        let call = ImageEditCall {
            model: &edit.model,
            prompt: edit.prompt.as_deref(),
            image: None,
            optional_params: &edit.optional_params,
            litellm_params: &edit.litellm_params,
            extra_headers: edit.extra_headers.as_ref(),
            timeout: duration(seconds)?,
        };
        let mut state = edit.logging(self.calls)?;
        let answer = self
            .calls
            .edit_http(&config, &call, &mut state)
            .await
            .map_err(|source| self.handler_failure(source))?;
        let mut hidden = config
            .hidden
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        // The transform's usage cost takes precedence over the raw provider price.
        let mut headers = answer.provider_headers.additional_headers;
        headers.extend(hidden.additional_headers);
        hidden.additional_headers = headers;
        *self.outcome.lock().unwrap_or_else(PoisonError::into_inner) = Ok(hidden);
        Ok(answer.response)
    }

    pub(super) fn handler_failure(&self, failure: HttpError<EditFailure>) -> ImageEditError {
        let cause = match failure {
            HttpError::Config(source) => source,
            HttpError::Request(source) => EditFailure::Request(source),
            HttpError::Client(source) => EditFailure::Client(source),
            HttpError::Logging(source) => return ImageEditError::Logging(source),
            HttpError::Provider(error) => {
                return ImageEditError::Provider(ProviderFailure {
                    status_code: error.status_code,
                    message: error.message,
                    status_code_is_synthesized: error.status_code_is_synthesized,
                });
            }
        };
        self.failed(cause)
    }

    // The SDK classifies the status while the route keeps the typed cause for the public error.
    pub(super) fn failed(&self, source: EditFailure) -> ImageEditError {
        let error = if let EditFailure::Reply(reply) = &source {
            ImageEditError::Provider(ProviderFailure {
                status_code: u16::try_from(reply.status_code).unwrap_or(500),
                message: reply.message.clone(),
                status_code_is_synthesized: false,
            })
        } else {
            ImageEditError::Raised(String::from("OpenRouter image edit failed"))
        };
        *self.outcome.lock().unwrap_or_else(PoisonError::into_inner) = Err(source);
        error
    }

    pub(super) fn metadata(
        self,
        exception: Option<&ImageEditException>,
    ) -> Result<ImageHiddenParams, ImageRouteFailure> {
        self.outcome
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
            .map_err(|source| {
                let status = exception.map_or(500, |mapped| mapped.class.metadata().status_code);
                error::provider_failure(status, source.to_string())
            })
    }

    async fn environment(&self, edit: &OwnedEdit) -> Result<(ImageHeaders, String), EditFailure> {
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

impl ImageEditProviderConfig for OpenRouterEdits<'_> {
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
            .map_err(|source| self.failed(EditFailure::Config(source)))
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum EditFailure {
    #[error("{0}")]
    Contract(#[from] ImageContractError),
    #[error("{0}")]
    Reply(#[from] OpenRouterError),
    #[error("the image edit request could not be built")]
    Request(#[from] RequestError),
    #[error("the image edit transport failed")]
    Client(#[from] ClientError),
    #[error("the clock's {0} seconds do not fit a timestamp")]
    Clock(u64, #[source] TryFromIntError),
    #[error("the OpenRouter credentials could not be resolved")]
    Secret(#[from] SecretLookupError),
    #[error("{0}")]
    Config(#[from] ImageConfigError),
}

pub(super) struct OpenRouterEdit {
    pub(super) body: ImageParams,
    pub(super) auth: ImageHeaders,
    pub(super) url: String,
    pub(super) clock: fn() -> u64,
    pub(super) hidden: Mutex<ImageHiddenParams>,
}

impl BaseImageEditConfig for OpenRouterEdit {
    type Error = EditFailure;

    fn get_supported_openai_params(&self, _model: &str) -> Vec<String> {
        Vec::from(SUPPORTED_PARAMS.map(str::to_owned))
    }

    // B999 mapped the options before the send, and the handler never maps again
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
    ) -> Result<(ImageParams, ImageFiles), EditFailure> {
        Ok((self.body.clone(), ImageFiles::new()))
    }

    fn transform_image_edit_response(
        &self,
        reply: ImageEditReply<'_>,
    ) -> Result<ImageResponse, EditFailure> {
        let seconds = (self.clock)();
        let created =
            i64::try_from(seconds).map_err(|source| EditFailure::Clock(seconds, source))?;
        let (response, hidden) = transform_response(reply.raw_response, created, reply.model)?;
        *self.hidden.lock().unwrap_or_else(PoisonError::into_inner) = hidden;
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
    ) -> Result<String, EditFailure> {
        Ok(self.url.clone())
    }

    fn use_multipart_form_data(&self) -> bool {
        false
    }
}
