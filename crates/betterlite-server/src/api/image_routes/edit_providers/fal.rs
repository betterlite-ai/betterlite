use std::sync::{Mutex, PoisonError};

use betterlite_core::api::fal::edit::error::FalEditError;
use betterlite_core::api::fal::edit::image_input::EditImage;
use betterlite_core::api::fal::edit::reply::transform_image_edit_response;
use betterlite_core::api::fal::edit::selector::{Config, for_model};
use betterlite_core::api::fal::edit::transformation::{
    EditRequest, transform_image_edit_request as generic_request,
};
use betterlite_core::api::fal::edit::{flux_lora_depth, params};
use betterlite_core::api::fal::images::error::FalImageError;
use betterlite_core::api::fal::images::settings::FalImageSettings;
use betterlite_core::api::image_edit_call::call::ImageEditStep;
use betterlite_core::api::image_edit_call::error::{ImageEditError, ProviderFailure};
use betterlite_core::api::image_edit_call::send::{ImageEditProvider, ImageEditSendRequest};
use betterlite_core::api::image_input_options::options::ImageEditOptionalRequestParams;
use betterlite_core::api::image_input_options::selection::{
    ImageEditProviderConfig, OptionalParamsPolicy, optional_params_image_edit,
};
use betterlite_core::operation::image_edit::ImageEditResult;
use betterlite_models::catalog::ModelCatalog;
use betterlite_openai::api::image_contracts::records::{
    ImageFile, ImageFiles, ImageHeaders, ImageParams, ImageResponse,
};
use betterlite_provider::api::image_contracts::edit::{
    BaseImageEditConfig, ImageEditEnvironment, ImageEditReply, ImageEditRequest,
};
use betterlite_provider::api::image_contracts::error::ImageContractError;
use secrecy::ExposeSecret as _;

use super::super::ImageCalls;
use super::super::operations::answer::answered;
use super::super::operations::seam::{SecretNames, config_secrets};
use super::super::success::now_seconds;
use super::super::transport::RecordingClient;
use super::edit_catalog::EditCatalog;
use super::handler::{OwnedEdit, handled};

const FAL_SECRETS: SecretNames<'static> = SecretNames {
    keys: &["FAL_AI_API_KEY"],
    base: "FAL_AI_API_BASE",
};

// get_fal_ai_image_edit_config's two configs through B2451's handler; the reply's provider fields wait here for the route's answer
pub(super) struct FalEdits<'call> {
    pub(super) calls: &'call ImageCalls,
    pub(super) client: &'call RecordingClient,
    pub(super) kept: &'call Mutex<Option<ImageEditResult>>,
    pub(super) catalog: EditCatalog<'call>,
}

impl ImageEditProvider for FalEdits<'_> {
    fn supported_openai_params(&self, model: &str) -> Vec<String> {
        supported(for_model(model))
    }

    // Fal takes a JSON body with the images inline as data URLs
    fn use_multipart_form_data(&self) -> bool {
        false
    }

    fn map_edit_options(
        &self,
        options: &ImageEditOptionalRequestParams,
        model: &str,
        policy: &OptionalParamsPolicy,
    ) -> Result<ImageParams, ImageEditError> {
        let mapper = FalOptions {
            config: for_model(model),
            catalog: &self.catalog.snapshot.catalog,
        };
        optional_params_image_edit(&mapper, model, options, policy)
    }

    // the handler carries one image, so the config holds every upload and the mask for its request transform
    fn send(&self, request: ImageEditSendRequest<'_>) -> Result<ImageEditStep<'_>, ImageEditError> {
        let edit = OwnedEdit::new(&request, None);
        let images = request.images.to_vec();
        let mask = request.mask.cloned();
        Ok(ImageEditStep::Pending(Box::pin(async move {
            let config = self.config(&edit, images, mask).await?;
            handled(self.calls, self.client, &config, &edit).await
        })))
    }
}

impl FalEdits<'_> {
    // validate_environment reads FAL_AI_API_KEY without a key of the call's own and raises without one; get_complete_url then reads FAL_AI_API_BASE without a base
    async fn config(
        &self,
        edit: &OwnedEdit,
        images: Vec<ImageFile>,
        mask: Option<ImageFile>,
    ) -> Result<FalEdit<'_>, ImageEditError> {
        let secrets = &self.calls.generation.secrets;
        let mut settings = FalImageSettings::default();
        let own_key = edit
            .api_key
            .as_ref()
            .filter(|key| !key.expose_secret().is_empty());
        let found = config_secrets(secrets, &FAL_SECRETS, own_key, edit.api_base.as_deref())
            .await
            .map_err(|source| ImageEditError::Raised(source.to_string()))?;
        settings.api_key = found.key;
        let auth = settings
            .authorize(&ImageHeaders::new(), own_key)
            .map_err(|missing| ImageEditError::Raised(missing.to_string()))?;
        if let Some(base) = found.base {
            base.expose_secret().clone_into(&mut settings.api_base);
        }
        Ok(FalEdit {
            selected: for_model(&edit.model),
            settings,
            auth,
            images,
            mask,
            kept: self.kept,
        })
    }
}

fn supported(config: Config) -> Vec<String> {
    let names: &[&str] = match config {
        Config::Generic => &params::GENERIC_OPENAI_PARAMS,
        Config::FluxLoraDepth => &flux_lora_depth::OPENAI_PARAMS,
    };
    names.iter().map(|name| (*name).to_owned()).collect()
}

// each config's map_openai_params, which drops a null option and renames the rest to Fal's names
struct FalOptions<'catalog> {
    config: Config,
    catalog: &'catalog ModelCatalog,
}

impl ImageEditProviderConfig for FalOptions<'_> {
    type Error = ImageEditError;
    type Mapped = ImageParams;

    fn supported_openai_params(&self, _model: &str) -> Vec<String> {
        supported(self.config)
    }

    fn map_openai_params(
        &self,
        options: &ImageEditOptionalRequestParams,
        model: &str,
        _drop_params: bool,
    ) -> Result<ImageParams, ImageEditError> {
        let given: ImageParams = serde_json::to_value(options).and_then(serde_json::from_value)?;
        Ok(match self.config {
            Config::Generic => params::map_openai_params(&given, model, self.catalog),
            Config::FluxLoraDepth => flux_lora_depth::map_openai_params(&given),
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum FalCallError {
    #[error(transparent)]
    Contract(#[from] ImageContractError),
    #[error(transparent)]
    Edit(#[from] FalEditError),
    #[error(transparent)]
    Answer(ImageEditError),
}

// a reply that is not JSON raises get_error_class with the upstream status; JSON that is not an object fails at response_json.get, a plain exception like the request checks
impl From<FalCallError> for ImageEditError {
    fn from(failure: FalCallError) -> Self {
        match failure {
            FalCallError::Edit(FalEditError::Reply {
                source:
                    FalImageError::ReplyTooLarge { status, .. }
                    | FalImageError::ReplyDecode { status, .. },
            }) => Self::Provider(ProviderFailure {
                status_code: status,
                message: failure.to_string(),
                status_code_is_synthesized: false,
            }),
            FalCallError::Answer(answer) => answer,
            FalCallError::Contract(_)
            | FalCallError::Edit(
                FalEditError::Reply {
                    source:
                        FalImageError::MissingApiKey
                        | FalImageError::ReplyNotAnObject { .. }
                        | FalImageError::UnsupportedParameters { .. }
                        | FalImageError::SizeNotText
                        | FalImageError::FieldNotText { .. },
                }
                | FalEditError::UnsupportedImage { .. }
                | FalEditError::MissingImages
                | FalEditError::ControlImages { .. }
                | FalEditError::ReadPath { .. }
                | FalEditError::Reader { .. },
            ) => Self::Raised(failure.to_string()),
        }
    }
}

// the picked config with the settings its key check passed, the uploads B999 handed the send and the slot the route answers from
struct FalEdit<'call> {
    selected: Config,
    settings: FalImageSettings,
    auth: ImageHeaders,
    images: Vec<ImageFile>,
    mask: Option<ImageFile>,
    kept: &'call Mutex<Option<ImageEditResult>>,
}

impl BaseImageEditConfig for FalEdit<'_> {
    type Error = FalCallError;

    fn get_supported_openai_params(&self, _model: &str) -> Vec<String> {
        supported(self.selected)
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
    ) -> Result<(ImageParams, ImageFiles), FalCallError> {
        let mut images: Vec<Option<EditImage<'_>>> = self
            .images
            .iter()
            .map(|image| Some(EditImage::Bytes(&image.content)))
            .collect();
        let mut mask: Vec<Option<EditImage<'_>>> = self
            .mask
            .iter()
            .map(|file| Some(EditImage::Bytes(&file.content)))
            .collect();
        let mut edit = EditRequest {
            prompt: request.prompt,
            images: &mut images,
            mask: &mut mask,
            options: &request.optional_params,
        };
        let form = match self.selected {
            Config::Generic => generic_request(&mut edit)?,
            Config::FluxLoraDepth => flux_lora_depth::transform_image_edit_request(&mut edit)?,
        };
        Ok((form.data, form.files))
    }

    // fal_images_to_image_objects keeps each image's width, height and content type, which B999's response has no place for
    fn transform_image_edit_response(
        &self,
        reply: ImageEditReply<'_>,
    ) -> Result<ImageResponse, FalCallError> {
        let raw = reply.raw_response;
        let decoded =
            transform_image_edit_response(raw.status_code, &raw.headers, &raw.body, now_seconds())?;
        let answer = answered(decoded)
            .map_err(|failure| FalCallError::Answer(ImageEditError::Raised(failure.message)))?;
        *self.kept.lock().unwrap_or_else(PoisonError::into_inner) = Some(ImageEditResult {
            reply: answer.reply,
            body: answer.body,
        });
        Ok(ImageResponse::default())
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
        _litellm_params: &ImageParams,
    ) -> Result<String, FalCallError> {
        Ok(self.selected.complete_url(&self.settings, api_base, model))
    }

    fn use_multipart_form_data(&self) -> bool {
        false
    }
}
