use std::collections::BTreeMap;
use std::sync::Mutex;

use betterlite_core::api::image_edit_call::call::ImageEditStep;
use betterlite_core::api::image_edit_call::error::ImageEditError;
use betterlite_core::api::image_edit_call::send::{ImageEditProvider, ImageEditSendRequest};
use betterlite_core::api::image_input_options::options::ImageEditOptionalRequestParams;
use betterlite_core::api::image_input_options::selection::{
    ImageEditProviderConfig, OptionalParamsPolicy, optional_params_image_edit,
};
use betterlite_core::operation::image_edit::ImageEditResult;
use betterlite_openai::api::image_contracts::records::{
    ImageFiles, ImageHeaders, ImageParams, ImageResponse,
};
use betterlite_openai::hosted_vllm_media::image_edit::{self, ImageEditConfigError};
use betterlite_openai::hosted_vllm_media::{API_BASE_ENV, API_KEY_ENV};
use betterlite_openai::image_edits::family::{ImageEditFamily, map_openai_params};
use betterlite_provider::api::image_contracts::edit::{
    BaseImageEditConfig, ImageEditEnvironment, ImageEditReply, ImageEditRequest,
};
use betterlite_provider::api::image_contracts::error::ImageContractError;
use secrecy::ExposeSecret as _;

use super::super::ImageCalls;
use super::super::transport::RecordingClient;
use super::OpenAiOptions;
use super::handler::{OwnedEdit, handled};
use super::openai::{HeldForm, kept_reply, sdk_form};

// HostedVLLMImageEditConfig through B2451's handler: OpenAI's form and reply, B8151's supported names, Authorization and URL
pub(super) struct HostedVllmEdits<'call> {
    pub(super) calls: &'call ImageCalls,
    pub(super) client: &'call RecordingClient,
    pub(super) kept: &'call Mutex<Option<ImageEditResult>>,
}

impl ImageEditProvider for HostedVllmEdits<'_> {
    fn supported_openai_params(&self, _model: &str) -> Vec<String> {
        image_edit::get_supported_openai_params()
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    fn use_multipart_form_data(&self) -> bool {
        true
    }

    fn map_edit_options(
        &self,
        options: &ImageEditOptionalRequestParams,
        model: &str,
        policy: &OptionalParamsPolicy,
    ) -> Result<ImageParams, ImageEditError> {
        optional_params_image_edit(&HostedVllmOptions, model, options, policy)
    }

    // vLLM-Omni refuses the mask name, so B999 raised or dropped it and OpenAI's transform finds no mask among the options
    fn send(&self, request: ImageEditSendRequest<'_>) -> Result<ImageEditStep<'_>, ImageEditError> {
        let edit = OwnedEdit::new(&request, None);
        let unmasked = ImageEditSendRequest {
            mask: None,
            ..request
        };
        let form = HeldForm(Mutex::new(Some(sdk_form(
            ImageEditFamily::OpenAi,
            &unmasked,
        )?)));
        Ok(ImageEditStep::Pending(Box::pin(async move {
            let config = HostedVllmEdit {
                form,
                environment: self.environment(&edit).await?,
                kept: self.kept,
            };
            handled(self.calls, self.client, &config, &edit).await
        })))
    }
}

impl HostedVllmEdits<'_> {
    // get_secret_str of the key without a key of the call's own, then of the base without a base, under the names B8151's functions look up
    async fn environment(
        &self,
        edit: &OwnedEdit,
    ) -> Result<BTreeMap<String, String>, ImageEditError> {
        let unset_key = edit
            .api_key
            .as_ref()
            .is_none_or(|key| key.expose_secret().is_empty());
        let unset_base = edit.api_base.as_deref().is_none_or(str::is_empty);
        let mut environment = BTreeMap::new();
        for (name, unset) in [(API_KEY_ENV, unset_key), (API_BASE_ENV, unset_base)] {
            if !unset {
                continue;
            }
            let found = self
                .calls
                .generation
                .secrets
                .secret_str(name)
                .await
                .map_err(|source| ImageEditError::Raised(source.to_string()))?;
            if let Some(value) = found {
                environment.insert(name.to_owned(), value.expose_secret().to_owned());
            }
        }
        Ok(environment)
    }
}

// HostedVLLMImageEditConfig's supported names over the map_openai_params it inherits from OpenAI
struct HostedVllmOptions;

impl ImageEditProviderConfig for HostedVllmOptions {
    type Error = ImageEditError;
    type Mapped = ImageParams;

    fn supported_openai_params(&self, _model: &str) -> Vec<String> {
        image_edit::get_supported_openai_params()
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    fn map_openai_params(
        &self,
        options: &ImageEditOptionalRequestParams,
        model: &str,
        drop_params: bool,
    ) -> Result<ImageParams, ImageEditError> {
        OpenAiOptions.map_openai_params(options, model, drop_params)
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum HostedVllmCallError {
    #[error(transparent)]
    Contract(#[from] ImageContractError),
    #[error(transparent)]
    Url(#[from] ImageEditConfigError),
    #[error(transparent)]
    Edit(#[from] ImageEditError),
}

// get_complete_url raises a ValueError; the reply keeps what OpenAI's transform raised
impl From<HostedVllmCallError> for ImageEditError {
    fn from(failure: HostedVllmCallError) -> Self {
        match failure {
            HostedVllmCallError::Edit(edit) => edit,
            HostedVllmCallError::Contract(_) | HostedVllmCallError::Url(_) => {
                Self::Raised(failure.to_string())
            }
        }
    }
}

// HostedVLLMImageEditConfig's overrides of OpenAIImageEditConfig, with OpenAI's form built before the handler ran
struct HostedVllmEdit<'call> {
    form: HeldForm,
    // what the secret reads found, which B8151's functions read before their placeholder key and missing-base error
    environment: BTreeMap<String, String>,
    kept: &'call Mutex<Option<ImageEditResult>>,
}

impl BaseImageEditConfig for HostedVllmEdit<'_> {
    type Error = HostedVllmCallError;

    fn get_supported_openai_params(&self, _model: &str) -> Vec<String> {
        image_edit::get_supported_openai_params()
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    fn map_openai_params(
        &self,
        image_edit_optional_params: &ImageParams,
        _model: &str,
        _drop_params: bool,
    ) -> ImageParams {
        map_openai_params(image_edit_optional_params)
    }

    fn transform_image_edit_request(
        &self,
        _request: ImageEditRequest<'_>,
    ) -> Result<(ImageParams, ImageFiles), HostedVllmCallError> {
        self.form.take().map_err(HostedVllmCallError::Edit)
    }

    fn transform_image_edit_response(
        &self,
        reply: ImageEditReply<'_>,
    ) -> Result<ImageResponse, HostedVllmCallError> {
        let raw = reply.raw_response;
        kept_reply(raw.status_code, &raw.body, self.kept).map_err(HostedVllmCallError::Edit)
    }

    fn validate_environment(&self, request: ImageEditEnvironment<'_>) -> ImageHeaders {
        image_edit::validate_environment(
            request.headers.clone(),
            request.api_key,
            &self.environment,
        )
    }

    fn get_complete_url(
        &self,
        _model: &str,
        api_base: Option<&str>,
        _litellm_params: &ImageParams,
    ) -> Result<String, HostedVllmCallError> {
        image_edit::get_complete_url(api_base, &self.environment).map_err(HostedVllmCallError::Url)
    }

    fn use_multipart_form_data(&self) -> bool {
        true
    }
}
