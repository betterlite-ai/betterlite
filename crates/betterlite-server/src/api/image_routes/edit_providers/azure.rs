use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use betterlite_azure::azure_urls::AzureUrlError;
use betterlite_azure::images::edit::{
    EditAuth, EditParams, EditUrl, finalize_edit_data, get_complete_url, validate_environment,
};
use betterlite_config::sections::azure_url_policy::AzureCredentials;
use betterlite_core::api::assistant_read_delete::sdk_dispatch::NoSources;
use betterlite_core::api::image_edit_call::call::ImageEditStep;
use betterlite_core::api::image_edit_call::error::ImageEditError;
use betterlite_core::api::image_edit_call::send::{ImageEditProvider, ImageEditSendRequest};
use betterlite_core::api::image_input_options::options::ImageEditOptionalRequestParams;
use betterlite_core::api::image_input_options::selection::{
    OptionalParamsPolicy, optional_params_image_edit,
};
use betterlite_core::operation::image_edit::ImageEditResult;
use betterlite_openai::api::image_contracts::records::{
    ImageFiles, ImageHeaders, ImageParams, ImageResponse,
};
use betterlite_openai::image_edits::family::{
    ImageEditFamily, SUPPORTED_OPENAI_PARAMS, map_openai_params,
};
use betterlite_openai::image_edits::request::ImageEditForm;
use betterlite_provider::api::image_contracts::edit::{
    BaseImageEditConfig, ImageEditEnvironment, ImageEditReply, ImageEditRequest,
};
use betterlite_provider::api::image_contracts::error::ImageContractError;
use secrecy::SecretString;

use super::super::ImageCalls;
use super::super::operations::azure::client_params;
use super::super::operations::seam::text_param;
use super::OpenAiOptions;
use super::handler::{OwnedEdit, handled};
use super::openai::{kept_reply, sdk_form};

// AzureImageEditConfig through B2451's handler: OpenAI's form and reply, and B536's auth, deployment URL and form finalize
pub(super) struct AzureEdits<'call> {
    pub(super) calls: &'call ImageCalls,
    // get_azure_credentials of the picked deployment's model_list entry
    pub(super) credentials: Option<&'call AzureCredentials>,
    pub(super) kept: &'call Mutex<Option<ImageEditResult>>,
}

impl ImageEditProvider for AzureEdits<'_> {
    fn supported_openai_params(&self, _model: &str) -> Vec<String> {
        SUPPORTED_OPENAI_PARAMS.map(str::to_owned).to_vec()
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
        optional_params_image_edit(&OpenAiOptions, model, options, policy)
    }

    // the form and the auth headers are built before the send, so the pending edit borrows only the route and holds no upload of its own
    fn send(&self, request: ImageEditSendRequest<'_>) -> Result<ImageEditStep<'_>, ImageEditError> {
        let edit = OwnedEdit::new(&request, None);
        let credentials = self.credentials.cloned().unwrap_or_default();
        let config = AzureEdit {
            form: Mutex::new(Some(sdk_form(ImageEditFamily::OpenAi, &request)?)),
            auth: self.auth(request.litellm_params, &credentials)?,
            credentials,
            default_api_version: &self
                .calls
                .generation
                .azure
                .endpoints
                .azure_default_api_version,
            kept: self.kept,
        };
        Ok(ImageEditStep::Pending(Box::pin(async move {
            handled(self.calls, &config, &edit).await
        })))
    }
}

impl AzureEdits<'_> {
    // _base_validate_azure_environment over litellm_params: its key, then the deployment's resolved one, else its Entra settings
    fn auth(
        &self,
        litellm_params: &ImageParams,
        credentials: &AzureCredentials,
    ) -> Result<ImageHeaders, ImageEditError> {
        let setup = &self.calls.generation;
        let client = client_params(litellm_params);
        let params = EditParams {
            api_key: text_param(litellm_params, "api_key").map(SecretString::from),
            azure_ad_token: client.azure_ad_token,
            auth: client.auth,
        };
        validate_environment(&EditAuth {
            headers: BTreeMap::new(),
            api_key: None,
            params: &params,
            credentials,
            environment: &setup.environment,
            sources: &NoSources,
            refresh_enabled: setup.azure.refresh_enabled,
            provider: None,
        })
        .map_err(|source| ImageEditError::Raised(source.to_string()))
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum AzureCallError {
    #[error(transparent)]
    Contract(#[from] ImageContractError),
    #[error(transparent)]
    Url(#[from] AzureUrlError),
    #[error(transparent)]
    Edit(#[from] ImageEditError),
    #[error("the Azure image edit form was already handed to the request")]
    FormSent,
}

// get_complete_url raises a ValueError; the reply keeps what OpenAI's transform raised
impl From<AzureCallError> for ImageEditError {
    fn from(failure: AzureCallError) -> Self {
        match failure {
            AzureCallError::Edit(edit) => edit,
            AzureCallError::Contract(_) | AzureCallError::Url(_) | AzureCallError::FormSent => {
                Self::Raised(failure.to_string())
            }
        }
    }
}

// AzureImageEditConfig's overrides of OpenAIImageEditConfig, with the form and auth headers built before the handler ran
struct AzureEdit<'call> {
    // taken once by the request transform, so the uploads move into the request instead of being copied
    form: Mutex<Option<ImageEditForm>>,
    auth: ImageHeaders,
    credentials: AzureCredentials,
    default_api_version: &'call str,
    kept: &'call Mutex<Option<ImageEditResult>>,
}

impl BaseImageEditConfig for AzureEdit<'_> {
    type Error = AzureCallError;

    fn get_supported_openai_params(&self, _model: &str) -> Vec<String> {
        SUPPORTED_OPENAI_PARAMS.map(str::to_owned).to_vec()
    }

    fn map_openai_params(
        &self,
        image_edit_optional_params: &ImageParams,
        _model: &str,
        _drop_params: bool,
    ) -> ImageParams {
        map_openai_params(image_edit_optional_params)
    }

    // the handler carries one image, so the form holds every upload B999 handed the send
    fn transform_image_edit_request(
        &self,
        _request: ImageEditRequest<'_>,
    ) -> Result<(ImageParams, ImageFiles), AzureCallError> {
        let taken = self
            .form
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let form = taken.ok_or(AzureCallError::FormSent)?;
        Ok((form.data, form.files))
    }

    fn transform_image_edit_response(
        &self,
        reply: ImageEditReply<'_>,
    ) -> Result<ImageResponse, AzureCallError> {
        let raw = reply.raw_response;
        kept_reply(raw.status_code, &raw.body, self.kept).map_err(AzureCallError::Edit)
    }

    fn validate_environment(&self, request: ImageEditEnvironment<'_>) -> ImageHeaders {
        let mut headers = request.headers.clone();
        headers.extend(self.auth.clone());
        headers
    }

    fn get_complete_url(
        &self,
        model: &str,
        api_base: Option<&str>,
        litellm_params: &ImageParams,
    ) -> Result<String, AzureCallError> {
        let url = get_complete_url(&EditUrl {
            model,
            api_base,
            api_version: text_param(litellm_params, "api_version"),
            credentials: &self.credentials,
            default_api_version: self.default_api_version,
        });
        url.map_err(AzureCallError::Url)
    }

    // ast-grep-ignore: no-long-names
    fn finalize_image_edit_request_data(
        &self,
        data: ImageParams,
        resolved_request_url: &str,
    ) -> ImageParams {
        finalize_edit_data(&data, resolved_request_url)
    }

    fn use_multipart_form_data(&self) -> bool {
        true
    }
}
