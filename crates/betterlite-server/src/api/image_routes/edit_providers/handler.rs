use std::time::Duration;

use betterlite_core::api::image_edit_call::error::{ImageEditError, ProviderFailure};
use betterlite_core::api::image_edit_call::send::ImageEditSendRequest;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::api::image_contracts::records::{
    ImageFile, ImageHeaders, ImageParams, ImageResponse,
};
use betterlite_provider::api::image_contracts::edit::BaseImageEditConfig;
use betterlite_provider::api::image_edit_http::asynchronous::async_image_edit_handler;
use betterlite_provider::api::image_edit_http::error::ImageEditHttpError;
use betterlite_provider::api::image_edit_http::service::{
    ImageEditCall as HandlerCall, ImageEditDeps, ImageEditOutcome,
};
use betterlite_provider::api::rerank_operations::logging::logging_state;
use secrecy::SecretString;

use super::super::{ImageCalls, transport::RecordingClient};
use crate::api::responses_read_routes::processor::ServerProcessor;

// one edit as B2451's handler takes it, owned, so the pending edit borrows only the route
pub(super) struct OwnedEdit {
    pub(super) model: String,
    pub(super) prompt: Option<String>,
    // the one image the handler's transform reads; a config that sends the whole list builds its form before the send
    pub(super) image: Option<ImageFile>,
    pub(super) optional_params: ImageParams,
    pub(super) litellm_params: ImageParams,
    pub(super) extra_headers: Option<ImageHeaders>,
    pub(super) api_key: Option<SecretString>,
    pub(super) api_base: Option<String>,
    // seconds: bedrock's caller value unchanged, every other branch's timeout or REQUEST_TIMEOUT
    pub(super) timeout: Option<f64>,
}

impl OwnedEdit {
    // the caller picks the upload the send reads, so no other upload is copied
    pub(super) fn new(request: &ImageEditSendRequest<'_>, image: Option<ImageFile>) -> Self {
        Self {
            model: request.model.to_owned(),
            prompt: request.prompt.map(str::to_owned),
            image,
            optional_params: request.optional_params.clone(),
            litellm_params: request.litellm_params.clone(),
            extra_headers: request.extra_headers.cloned(),
            api_key: request.api_key.map(SecretString::from),
            api_base: request.api_base.map(str::to_owned),
            timeout: request.timeout,
        }
    }

    // Logging's state for the provider call, as image_edit hands its logging object to the handler
    pub(super) fn logging(&self, calls: &ImageCalls) -> Result<LoggingState, ImageEditError> {
        let redactor = &calls.executor.redactor;
        logging_state(
            redactor,
            "aimage_edit",
            &self.model,
            "",
            &self.litellm_params,
        )
        .map_err(|source| ImageEditError::Raised(source.to_string()))
    }
}

// a timeout B999 checked as finite and not negative, as the transport's Duration
pub(super) fn duration(seconds: f64) -> Result<Duration, ImageEditError> {
    Duration::try_from_secs_f64(seconds)
        .map_err(|_invalid| ImageEditError::InvalidTimeout { seconds })
}

// llm_http_handler.async_image_edit_handler with the provider's config, over the route's pooled client
pub(super) async fn handled<Config>(
    calls: &ImageCalls,
    client: &RecordingClient,
    config: &Config,
    edit: &OwnedEdit,
) -> Result<ImageResponse, ImageEditError>
where
    Config: BaseImageEditConfig,
    ImageEditError: From<Config::Error>,
{
    send((calls, client), config, edit, raised)
        .await
        .map(|outcome| outcome.response)
}

// OpenRouter also reads the provider headers and preserves its typed transform errors.
pub(super) async fn send<Config, Raise>(
    (calls, client): (&ImageCalls, &RecordingClient),
    config: &Config,
    edit: &OwnedEdit,
    raise: Raise,
) -> Result<ImageEditOutcome, ImageEditError>
where
    Config: BaseImageEditConfig,
    Raise: FnOnce(ImageEditHttpError<Config::Error>) -> ImageEditError,
{
    // every branch but bedrock gets the call's timeout or REQUEST_TIMEOUT from B999, so a missing one is a bug upstream of the send
    let seconds = edit.timeout.ok_or_else(|| {
        ImageEditError::Invalid(String::from("the image edit handler needs a timeout"))
    })?;
    let timeout = duration(seconds)?;
    let mut state = edit.logging(calls)?;
    let env = ServerProcessor::env(&calls.executor.redactor);
    let mut log = LogContext {
        state: &mut state,
        env: &env,
    };
    let deps = ImageEditDeps {
        config,
        source: client,
        supplied: None,
    };
    // the handler's transforms take one image; the configs that send more hold the list themselves
    let call = HandlerCall {
        model: &edit.model,
        prompt: edit.prompt.as_deref(),
        image: edit.image.as_ref(),
        optional_params: &edit.optional_params,
        litellm_params: &edit.litellm_params,
        extra_headers: edit.extra_headers.as_ref(),
        timeout,
    };
    async_image_edit_handler(&deps, &call, &mut log)
        .await
        .map_err(raise)
}

// the provider's answer keeps its status, each config says what its own exceptions raise, and the request build or client failed before any send
fn raised<ConfigError>(failure: ImageEditHttpError<ConfigError>) -> ImageEditError
where
    ImageEditError: From<ConfigError>,
{
    match failure {
        ImageEditHttpError::Provider(error) => ImageEditError::Provider(ProviderFailure {
            status_code: error.status_code,
            message: error.message,
            status_code_is_synthesized: error.status_code_is_synthesized,
        }),
        ImageEditHttpError::Config(source) => ImageEditError::from(source),
        ImageEditHttpError::Logging(source) => ImageEditError::Logging(source),
        ImageEditHttpError::Request(source) => ImageEditError::Raised(source.to_string()),
        ImageEditHttpError::Client(source) => ImageEditError::Transport {
            message: source.to_string(),
        },
    }
}
