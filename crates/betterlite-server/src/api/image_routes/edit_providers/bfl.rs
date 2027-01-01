use betterlite_core::api::bfl::edit::media::{MaskInput, SuppliedMedia};
use betterlite_core::api::bfl::edit::{
    MULTIPART_FORM_DATA, SUPPORTED_OPENAI_PARAMS, map_openai_params,
};
use betterlite_core::api::bfl::edit_call::error::EditCallError;
use betterlite_core::api::bfl::edit_call::prepare::PreparedEdit;
use betterlite_core::api::bfl::edit_call::{EditCall, EditExecutor, prepare_call};
use betterlite_core::api::bfl::generation::BflImageResponse;
use betterlite_core::api::bfl::generation_call::params::CallParams;
use betterlite_core::api::bfl::poll::{MonotonicClock, TokioSleeper};
use betterlite_core::api::image_edit_call::call::ImageEditStep;
use betterlite_core::api::image_edit_call::error::{ImageEditError, ProviderFailure};
use betterlite_core::api::image_edit_call::send::{ImageEditProvider, ImageEditSendRequest};
use betterlite_core::api::image_input_options::options::ImageEditOptionalRequestParams;
use betterlite_core::api::image_input_options::selection::{
    ImageEditProviderConfig, OptionalParamsPolicy, optional_params_image_edit,
};
use betterlite_http::client_kind::SuppliedClient;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_openai::api::image_contracts::records::{ImageFile, ImageParams};
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use tokio::time::Instant;

use super::super::ImageCalls;
use super::super::operations::bfl::{bfl_images, configured};
use super::super::success::now_seconds;
use super::super::transport::RecordingClient;
use super::handler::{OwnedEdit, duration};
use crate::api::responses_read_routes::processor::ServerProcessor;

// bfl_image_edit.image_edit: B1518's submit and poll over the route's pooled client, with the call's own key and base from its litellm_params
pub(super) struct BflEdits<'call> {
    pub(super) calls: &'call ImageCalls,
    pub(super) client: &'call RecordingClient,
}

impl ImageEditProvider for BflEdits<'_> {
    fn supported_openai_params(&self, _model: &str) -> Vec<String> {
        Vec::from(SUPPORTED_OPENAI_PARAMS.map(str::to_owned))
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
        optional_params_image_edit(&BflOptions, model, options, policy)
    }

    // the handler reads the first upload of the list, and the mask beside it, when it builds the submission
    fn send(&self, request: ImageEditSendRequest<'_>) -> Result<ImageEditStep<'_>, ImageEditError> {
        let edit = OwnedEdit::new(&request, None);
        let uploads = Uploads {
            images: request.images.to_vec(),
            mask: request.mask.cloned(),
            asynchronous: request.asynchronous,
        };
        Ok(ImageEditStep::Pending(Box::pin(async move {
            let response = self.edited(&edit, uploads).await.map_err(failed)?;
            Ok(bfl_images(response))
        })))
    }
}

// what the pending edit owns beside the call: the uploads and which entry point the proxy called
struct Uploads {
    images: Vec<ImageFile>,
    mask: Option<ImageFile>,
    asynchronous: bool,
}

impl BflEdits<'_> {
    async fn edited(
        &self,
        edit: &OwnedEdit,
        uploads: Uploads,
    ) -> Result<BflImageResponse, BflEditFailure> {
        let params = CallParams {
            api_key: edit.api_key.clone(),
            api_base: edit.api_base.clone(),
        };
        let configured = configured(&self.calls.generation.secrets, &params).await?;
        let timeout = edit.timeout.map(duration).transpose()?;
        let extra_headers: Vec<(String, String)> =
            edit.extra_headers.clone().into_iter().flatten().collect();
        let images = uploads
            .images
            .into_iter()
            .map(|file| SuppliedMedia::Bytes(file.content));
        let mut image = SuppliedMedia::List(images.collect());
        let mut mask = uploads.mask.map(|file| SuppliedMedia::Bytes(file.content));
        let mut call = EditCall {
            model: &edit.model,
            prompt: edit.prompt.as_deref(),
            image: Some(&mut image),
            mask: mask.as_mut().map_or(MaskInput::Absent, MaskInput::Media),
            optional_params: &edit.optional_params,
            params,
            extra_headers: &extra_headers,
            timeout,
            aimage_edit: uploads.asynchronous,
            max_depth: self.calls.generation.max_recurse_depth,
            configured_key: configured.key.as_ref(),
            configured_base: &configured.base,
            now_seconds: now_seconds(),
        };
        let prepared = self.prepared(edit, &mut call)?;
        Ok(self.executed(&call, &prepared).await?)
    }

    // the pre-call record goes on the edit's own logging state before the POST, as the handler logs it
    fn prepared(
        &self,
        edit: &OwnedEdit,
        call: &mut EditCall<'_>,
    ) -> Result<PreparedEdit, BflEditFailure> {
        let mut state = edit.logging(self.calls)?;
        let env = ServerProcessor::env(&self.calls.executor.redactor);
        let mut log = LogContext {
            state: &mut state,
            env: &env,
        };
        let prepared = prepare_call(call, &mut log);
        self.client.carry(&mut state);
        Ok(prepared?)
    }

    // B1518's executor over the route's pooled client, polling on the tokio clock; no call hands in a client of its own
    async fn executed(
        &self,
        call: &EditCall<'_>,
        prepared: &PreparedEdit,
    ) -> Result<BflImageResponse, EditCallError> {
        EditExecutor {
            provider: self.client,
            clock: &MonotonicClock {
                origin: Instant::now(),
            },
            sleeper: &TokioSleeper,
        }
        .image_edit(call, prepared, None::<SuppliedClient<'_, ProxiedClient>>)
        .await
    }
}

#[derive(Debug, thiserror::Error)]
enum BflEditFailure {
    #[error(transparent)]
    Call(#[from] EditCallError),
    #[error(transparent)]
    Secret(#[from] SecretLookupError),
    #[error(transparent)]
    Edit(#[from] ImageEditError),
}

// every BFL step raises BlackForestLabsError with the status it set, and a 500 where it set none
fn failed(failure: BflEditFailure) -> ImageEditError {
    match failure {
        BflEditFailure::Call(error) => ImageEditError::Provider(ProviderFailure {
            status_code: error.status().unwrap_or(500),
            message: error.to_string(),
            status_code_is_synthesized: false,
        }),
        BflEditFailure::Secret(source) => ImageEditError::Raised(source.to_string()),
        BflEditFailure::Edit(error) => error,
    }
}

// BlackForestLabsImageEditConfig.map_openai_params, which keeps BFL's own names and defaults the output format to png
struct BflOptions;

impl ImageEditProviderConfig for BflOptions {
    type Error = ImageEditError;
    type Mapped = ImageParams;

    fn supported_openai_params(&self, _model: &str) -> Vec<String> {
        Vec::from(SUPPORTED_OPENAI_PARAMS.map(str::to_owned))
    }

    fn map_openai_params(
        &self,
        options: &ImageEditOptionalRequestParams,
        model: &str,
        drop_params: bool,
    ) -> Result<ImageParams, ImageEditError> {
        let given: ImageParams = serde_json::to_value(options).and_then(serde_json::from_value)?;
        Ok(map_openai_params(&given, model, drop_params))
    }
}
