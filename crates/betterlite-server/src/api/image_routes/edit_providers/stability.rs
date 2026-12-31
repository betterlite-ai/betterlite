use std::slice;
use std::sync::PoisonError;

use betterlite_core::api::image_edit_call::call::ImageEditStep;
use betterlite_core::api::image_edit_call::error::{ImageEditError, ProviderFailure};
use betterlite_core::api::image_edit_call::send::{ImageEditProvider, ImageEditSendRequest};
use betterlite_core::api::image_input_options::options::ImageEditOptionalRequestParams;
use betterlite_core::api::image_input_options::selection::{
    ImageEditProviderConfig, OptionalParamsPolicy, optional_params_image_edit,
};
use betterlite_core::api::stability::edit::error::StabilityEditError;
use betterlite_core::api::stability::edit::reply::{CatalogPrices, transform_image_edit_response};
use betterlite_core::api::stability::edit::request::transform_image_edit_request;
use betterlite_core::api::stability::edit::types::{EditOptions, EditValue};
use betterlite_core::api::stability::edit::{StabilityEditSettings, StabilityImageEditConfig};
use betterlite_openai::api::image_contracts::records::{
    ImageFile, ImageFiles, ImageHeaders, ImageParams, ImageResponse,
};
use betterlite_provider::api::image_contracts::edit::{
    BaseImageEditConfig, ImageEditEnvironment, ImageEditReply, ImageEditRequest,
};
use betterlite_provider::api::image_contracts::error::ImageContractError;
use secrecy::ExposeSecret as _;

use super::super::ImageCalls;
use super::super::success::now_seconds;
use super::super::transport::RecordingClient;
use super::EditCatalog;
use super::handler::{OwnedEdit, handled};

const API_KEY_SECRET: &str = "STABILITY_API_KEY";
const API_BASE_SECRET: &str = "STABILITY_API_BASE";

// StabilityImageEditConfig through B2451's handler, its key and base read through LiveSecrets when the call leaves them unset
pub(super) struct StabilityEdits<'call> {
    pub(super) calls: &'call ImageCalls,
    pub(super) client: &'call RecordingClient,
    pub(super) catalog: EditCatalog<'call>,
}

impl ImageEditProvider for StabilityEdits<'_> {
    fn supported_openai_params(&self, _model: &str) -> Vec<String> {
        Vec::from(StabilityImageEditConfig::SUPPORTED_OPENAI_PARAMS.map(str::to_owned))
    }

    fn use_multipart_form_data(&self) -> bool {
        StabilityImageEditConfig::MULTIPART_FORM_DATA
    }

    fn map_edit_options(
        &self,
        options: &ImageEditOptionalRequestParams,
        model: &str,
        policy: &OptionalParamsPolicy,
    ) -> Result<ImageParams, ImageEditError> {
        optional_params_image_edit(&StabilityOptions, model, options, policy)
    }

    // the secret reads are awaited, so the pending edit owns the call and borrows only the route
    fn send(&self, request: ImageEditSendRequest<'_>) -> Result<ImageEditStep<'_>, ImageEditError> {
        let edit = OwnedEdit::new(&request, request.images.first().cloned());
        let mask = request.mask.cloned();
        Ok(ImageEditStep::Pending(Box::pin(async move {
            let config = self.config(&edit, mask).await?;
            handled(self.calls, self.client, &config, &edit).await
        })))
    }
}

impl StabilityEdits<'_> {
    // the handler's validate_environment reads STABILITY_API_KEY without a key of the call's own and raises without one; get_complete_url then reads STABILITY_API_BASE without a base
    async fn config(
        &self,
        edit: &OwnedEdit,
        mask: Option<ImageFile>,
    ) -> Result<StabilityEdit<'_>, ImageEditError> {
        let secrets = &self.calls.generation.secrets;
        let own_key = edit
            .api_key
            .as_ref()
            .filter(|key| !key.expose_secret().is_empty());
        let mut settings = StabilityEditSettings {
            api_key: None,
            api_base: None,
        };
        if own_key.is_none() {
            settings.api_key = secrets
                .secret_str(API_KEY_SECRET)
                .await
                .map_err(|source| ImageEditError::Raised(source.to_string()))?;
        }
        let mut config = StabilityImageEditConfig { settings };
        let auth = config
            .validate_environment(ImageHeaders::new(), own_key)
            .map_err(|missing| ImageEditError::Raised(missing.to_string()))?;
        if edit.api_base.as_deref().is_none_or(str::is_empty) {
            let base = secrets
                .secret_str(API_BASE_SECRET)
                .await
                .map_err(|source| ImageEditError::Raised(source.to_string()))?;
            config.settings.api_base = base.map(|found| found.expose_secret().to_owned());
        }
        Ok(StabilityEdit {
            config,
            auth,
            mask,
            client: self.client,
            prices: CatalogPrices {
                catalog: &self.catalog.snapshot.catalog,
            },
        })
    }
}

// StabilityImageEditConfig.map_openai_params over the options B999 selected; the mask is still its name here
struct StabilityOptions;

impl ImageEditProviderConfig for StabilityOptions {
    type Error = ImageEditError;
    type Mapped = ImageParams;

    fn supported_openai_params(&self, _model: &str) -> Vec<String> {
        Vec::from(StabilityImageEditConfig::SUPPORTED_OPENAI_PARAMS.map(str::to_owned))
    }

    fn map_openai_params(
        &self,
        options: &ImageEditOptionalRequestParams,
        model: &str,
        drop_params: bool,
    ) -> Result<ImageParams, ImageEditError> {
        let params: ImageParams = serde_json::to_value(options).and_then(serde_json::from_value)?;
        let requested: EditOptions = params
            .into_iter()
            .map(|(name, value)| (name, EditValue::Json(value)))
            .collect();
        let mapped = StabilityImageEditConfig::map_openai_params(&requested, model, drop_params)
            .map_err(|refused| ImageEditError::Raised(refused.to_string()))?;
        mapped
            .into_iter()
            .map(|(name, value)| match value {
                EditValue::Json(json) => Ok((name, json)),
                EditValue::Files(_files) => Err(ImageEditError::Raised(format!(
                    "the {name} option is a file"
                ))),
            })
            .collect()
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum StabilityCallError {
    #[error(transparent)]
    Contract(#[from] ImageContractError),
    #[error(transparent)]
    Edit(#[from] StabilityEditError),
}

// the reply checks raise get_error_class with the upstream status; the request checks are ValueErrors
impl From<StabilityCallError> for ImageEditError {
    fn from(failure: StabilityCallError) -> Self {
        match failure {
            StabilityCallError::Edit(StabilityEditError::Reply(reply)) => {
                Self::Provider(ProviderFailure {
                    status_code: reply.status(),
                    message: reply.to_string(),
                    status_code_is_synthesized: false,
                })
            }
            StabilityCallError::Contract(_)
            | StabilityCallError::Edit(
                StabilityEditError::MissingApiKey
                | StabilityEditError::UnsupportedParameter { .. }
                | StabilityEditError::RequestField { .. }
                | StabilityEditError::MissingFile { .. }
                | StabilityEditError::CostValue(_),
            ) => Self::Raised(failure.to_string()),
        }
    }
}

// the config's transforms with the headers its key check built before the handler ran
struct StabilityEdit<'catalog> {
    config: StabilityImageEditConfig,
    auth: ImageHeaders,
    // B999 hands the mask file beside the options, where LiteLLM's transform reads it among them
    mask: Option<ImageFile>,
    client: &'catalog RecordingClient,
    prices: CatalogPrices<'catalog>,
}

impl BaseImageEditConfig for StabilityEdit<'_> {
    type Error = StabilityCallError;

    fn get_supported_openai_params(&self, _model: &str) -> Vec<String> {
        Vec::from(StabilityImageEditConfig::SUPPORTED_OPENAI_PARAMS.map(str::to_owned))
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
    ) -> Result<(ImageParams, ImageFiles), StabilityCallError> {
        let mut options: EditOptions = request
            .optional_params
            .into_iter()
            .map(|(name, value)| (name, EditValue::Json(value)))
            .collect();
        if let Some(mask) = &self.mask {
            options.insert(String::from("mask"), EditValue::Files(vec![mask.clone()]));
        }
        let image = request.image.map(slice::from_ref);
        let built = transform_image_edit_request(request.prompt, image, &options)?;
        Ok((built.data, built.files))
    }

    fn transform_image_edit_response(
        &self,
        reply: ImageEditReply<'_>,
    ) -> Result<ImageResponse, StabilityCallError> {
        let answer = transform_image_edit_response(
            reply.model,
            reply.raw_response,
            now_seconds(),
            &self.prices,
        )?;
        let mut recorded = self
            .client
            .record
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        recorded.additional = answer.additional_headers;
        Ok(answer.response)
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
    ) -> Result<String, StabilityCallError> {
        Ok(self
            .config
            .get_complete_url(api_base, litellm_params, model))
    }

    fn use_multipart_form_data(&self) -> bool {
        StabilityImageEditConfig::MULTIPART_FORM_DATA
    }
}
