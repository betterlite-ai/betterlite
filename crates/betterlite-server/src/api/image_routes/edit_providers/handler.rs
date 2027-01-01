use std::time::Duration;

use betterlite_core::api::image_edit_call::error::{ImageEditError, ProviderFailure};
use betterlite_core::api::image_edit_call::logging::{ImageEditLogger, PreCallRecord};
use betterlite_core::api::image_edit_call::send::ImageEditSendRequest;
use betterlite_core::operation::image_generation::ImageRouteFailure;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_pre_post::error::PrePostError;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::updates::{self, CallUpdate};
use betterlite_models::decisions::Json;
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
use indexmap::IndexMap;
use secrecy::SecretString;

use super::super::transport::RecordingClient;
use super::super::{ImageCalls, error};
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

    pub(super) fn handler_call(&self) -> Result<HandlerCall<'_>, ImageEditError> {
        // every branch but bedrock gets the call's timeout or REQUEST_TIMEOUT from B999, so a missing one is a bug upstream of the send
        let seconds = self.timeout.ok_or_else(|| {
            ImageEditError::Invalid(String::from("the image edit handler needs a timeout"))
        })?;
        let timeout = duration(seconds)?;
        // the handler's transforms take one image; the configs that send more hold the list themselves
        Ok(HandlerCall {
            model: &self.model,
            prompt: self.prompt.as_deref(),
            image: self.image.as_ref(),
            optional_params: &self.optional_params,
            litellm_params: &self.litellm_params,
            extra_headers: self.extra_headers.as_ref(),
            timeout,
        })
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
    let call = edit.handler_call()?;
    let mut state = edit.logging(calls)?;
    let outcome = edit_http((calls, client), config, &call, &mut state).await;
    outcome.map(|answer| answer.response).map_err(raised)
}

// OpenRouter also reads the provider headers and preserves typed failures.
pub(super) async fn edit_http<Config>(
    (calls, client): (&ImageCalls, &RecordingClient),
    config: &Config,
    call: &HandlerCall<'_>,
    state: &mut LoggingState,
) -> Result<ImageEditOutcome, ImageEditHttpError<Config::Error>>
where
    Config: BaseImageEditConfig,
{
    let env = ServerProcessor::env(&calls.executor.redactor);
    let mut log = LogContext { state, env: &env };
    let deps = ImageEditDeps {
        config,
        source: client,
        supplied: None,
    };
    async_image_edit_handler(&deps, call, &mut log).await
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

// Logging.update_from_kwargs on the call's logging object, with the kwargs image_edit received
pub(super) struct RouteEditLogger {
    state: LoggingState,
    kwargs: ImageParams,
}

impl ImageEditLogger for RouteEditLogger {
    fn update_from_kwargs(&mut self, record: PreCallRecord) -> Result<(), PrePostError> {
        let update = CallUpdate {
            model: Some(record.model),
            user: record.user,
            optional_params: record.optional_params,
            additional_params: IndexMap::from([(
                String::from("custom_llm_provider"),
                Json::Text(record.custom_llm_provider),
            )]),
        };
        updates::update_from_kwargs(
            &mut self.state,
            &self.kwargs,
            Some(&record.litellm_params),
            update,
        )
        .map_err(|source| PrePostError::CallbackFailed {
            message: source.to_string(),
        })
    }
}

impl RouteEditLogger {
    pub(super) fn prepare(
        calls: &ImageCalls,
        model: &str,
        kwargs: &ImageParams,
    ) -> Result<Self, ImageRouteFailure> {
        let state = logging_state(&calls.executor.redactor, "aimage_edit", model, "", kwargs)
            .map_err(|source| error::provider_failure(500, source.to_string()))?;
        Ok(Self {
            state,
            kwargs: kwargs.clone(),
        })
    }
}
