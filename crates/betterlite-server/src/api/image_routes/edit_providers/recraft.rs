use std::collections::BTreeMap;
use std::slice;

use betterlite_core::api::image_edit_call::call::ImageEditStep;
use betterlite_core::api::image_edit_call::error::{ImageEditError, ProviderFailure};
use betterlite_core::api::image_edit_call::send::{ImageEditProvider, ImageEditSendRequest};
use betterlite_core::api::image_input_options::options::ImageEditOptionalRequestParams;
use betterlite_core::api::image_input_options::selection::{
    ImageEditProviderConfig, OptionalParamsPolicy, optional_params_image_edit,
};
use betterlite_core::api::recraft::edit::RecraftImageEditConfig;
// ast-grep-ignore: no-long-names
use betterlite_core::api::recraft::generation::get_recraft_image_generation_config as recraft_config;
use betterlite_core::api::recraft::reply::RecraftReplyError;
use betterlite_openai::api::image_contracts::records::{
    ImageFile, ImageFiles, ImageHeaders, ImageParams, ImageResponse,
};
use betterlite_provider::api::image_contracts::edit::{
    BaseImageEditConfig, ImageEditEnvironment, ImageEditReply, ImageEditRequest,
};
use betterlite_provider::api::image_contracts::error::ImageContractError;
use secrecy::ExposeSecret as _;

use super::super::ImageCalls;
use super::super::operations::seam::{RECRAFT_SECRETS, config_secrets};
use super::super::success::now_seconds;
use super::super::transport::RecordingClient;
use super::handler::{OwnedEdit, handled};

// RecraftImageEditConfig through B2451's handler, its key and base read through LiveSecrets when the call leaves them unset
pub(super) struct RecraftEdits<'call> {
    pub(super) calls: &'call ImageCalls,
    pub(super) client: &'call RecordingClient,
}

impl ImageEditProvider for RecraftEdits<'_> {
    fn supported_openai_params(&self, _model: &str) -> Vec<String> {
        Vec::from(RecraftImageEditConfig::SUPPORTED_OPENAI_PARAMS.map(str::to_owned))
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
        optional_params_image_edit(&RecraftOptions, model, options, policy)
    }

    // Recraft takes one image, so only the first upload reaches the form; the proxy hands BytesIO, so the transform names it image.png
    fn send(&self, request: ImageEditSendRequest<'_>) -> Result<ImageEditStep<'_>, ImageEditError> {
        let image = request.images.first().map(|file| ImageFile {
            filename: None,
            content: file.content.clone(),
            content_type: file.content_type.clone(),
        });
        let edit = OwnedEdit::new(&request, image);
        Ok(ImageEditStep::Pending(Box::pin(async move {
            let config = self.config(&edit).await?;
            handled(self.calls, self.client, &config, &edit).await
        })))
    }
}

impl RecraftEdits<'_> {
    // validate_environment reads RECRAFT_API_KEY without a key of the call's own and raises without one; get_complete_url then reads RECRAFT_API_BASE without a base
    async fn config(&self, edit: &OwnedEdit) -> Result<RecraftEdit, ImageEditError> {
        let secrets = &self.calls.generation.secrets;
        // an empty environment leaves the key unset and the base at Recraft's default, so the reads below decide both
        let settings = recraft_config(&edit.model, &BTreeMap::<String, String>::new()).settings;
        let mut config = RecraftImageEditConfig { settings };
        let own_key = edit
            .api_key
            .as_ref()
            .filter(|key| !key.expose_secret().is_empty());
        let found = config_secrets(secrets, &RECRAFT_SECRETS, own_key, edit.api_base.as_deref())
            .await
            .map_err(|source| ImageEditError::Raised(source.to_string()))?;
        config.settings.api_key = found.key;
        let auth = config
            .validate_environment(ImageHeaders::new(), own_key)
            .map_err(|missing| ImageEditError::Raised(missing.to_string()))?;
        if let Some(base) = found.base {
            base.expose_secret()
                .clone_into(&mut config.settings.api_base);
        }
        Ok(RecraftEdit { config, auth })
    }
}

// RecraftImageEditConfig.map_openai_params, which keeps only its three names whatever drop_params says
struct RecraftOptions;

impl ImageEditProviderConfig for RecraftOptions {
    type Error = ImageEditError;
    type Mapped = ImageParams;

    fn supported_openai_params(&self, _model: &str) -> Vec<String> {
        Vec::from(RecraftImageEditConfig::SUPPORTED_OPENAI_PARAMS.map(str::to_owned))
    }

    fn map_openai_params(
        &self,
        options: &ImageEditOptionalRequestParams,
        model: &str,
        drop_params: bool,
    ) -> Result<ImageParams, ImageEditError> {
        let params: ImageParams = serde_json::to_value(options).and_then(serde_json::from_value)?;
        Ok(RecraftImageEditConfig::map_openai_params(
            params,
            model,
            drop_params,
        ))
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum RecraftCallError {
    #[error(transparent)]
    Contract(#[from] ImageContractError),
    #[error(transparent)]
    Reply(#[from] RecraftReplyError),
    #[error("the Recraft edit form is not a JSON object")]
    Form(#[source] serde_json::Error),
}

// a reply that is not JSON raises get_error_class with the upstream status; every other failure is a plain exception
impl From<RecraftCallError> for ImageEditError {
    fn from(failure: RecraftCallError) -> Self {
        match failure {
            RecraftCallError::Reply(RecraftReplyError::Malformed { status, source, .. }) => {
                Self::Provider(ProviderFailure {
                    status_code: status,
                    message: format!("Error transforming image edit response: {source}"),
                    status_code_is_synthesized: false,
                })
            }
            RecraftCallError::Reply(
                RecraftReplyError::NotObject
                | RecraftReplyError::MissingData
                | RecraftReplyError::DataShape
                | RecraftReplyError::ImageShape
                | RecraftReplyError::ImageField { .. },
            )
            | RecraftCallError::Contract(_)
            | RecraftCallError::Form(_) => Self::Raised(failure.to_string()),
        }
    }
}

// the config's transforms with the Bearer header its key check built before the handler ran
struct RecraftEdit {
    config: RecraftImageEditConfig,
    auth: ImageHeaders,
}

impl BaseImageEditConfig for RecraftEdit {
    type Error = RecraftCallError;

    fn get_supported_openai_params(&self, _model: &str) -> Vec<String> {
        Vec::from(RecraftImageEditConfig::SUPPORTED_OPENAI_PARAMS.map(str::to_owned))
    }

    // B999 mapped the options before the handler, and the handler never maps again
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
        request: ImageEditRequest<'_>,
    ) -> Result<(ImageParams, ImageFiles), RecraftCallError> {
        let image = request.image.map(slice::from_ref);
        let (body, files) = RecraftImageEditConfig::transform_image_edit_request(
            request.model,
            request.prompt,
            image,
            request.optional_params,
        );
        let data = serde_json::to_value(body)
            .and_then(serde_json::from_value)
            .map_err(RecraftCallError::Form)?;
        Ok((data, files))
    }

    fn transform_image_edit_response(
        &self,
        reply: ImageEditReply<'_>,
    ) -> Result<ImageResponse, RecraftCallError> {
        Ok(RecraftImageEditConfig::transform_image_edit_response(
            reply.raw_response,
            now_seconds(),
        )?)
    }

    fn validate_environment(&self, request: ImageEditEnvironment<'_>) -> ImageHeaders {
        let mut headers = request.headers.clone();
        headers.extend(self.auth.clone());
        headers
    }

    fn get_complete_url(
        &self,
        _model: &str,
        api_base: Option<&str>,
        _litellm_params: &ImageParams,
    ) -> Result<String, RecraftCallError> {
        Ok(self.config.get_complete_url(api_base))
    }
}
