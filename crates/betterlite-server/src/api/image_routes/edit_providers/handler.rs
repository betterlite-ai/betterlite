use std::time::Duration;

use betterlite_core::api::image_edit_call::error::{ImageEditError, ProviderFailure};
use betterlite_core::api::image_edit_call::send::ImageEditSendRequest;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_openai::api::image_contracts::records::{
    ImageFile, ImageHeaders, ImageParams, ImageResponse,
};
use betterlite_provider::api::image_contracts::edit::BaseImageEditConfig;
use betterlite_provider::api::image_edit_http::asynchronous::async_image_edit_handler;
use betterlite_provider::api::image_edit_http::error::ImageEditHttpError;
use betterlite_provider::api::image_edit_http::service::{
    ImageEditCall as HandlerCall, ImageEditDeps,
};
use betterlite_provider::api::rerank_operations::logging::logging_state;
use secrecy::SecretString;

use super::super::ImageCalls;
use crate::api::responses_read_routes::processor::{ProxiedSource, ServerProcessor};

// one edit as B2451's handler takes it, owned, so the pending edit borrows only the route
pub(super) struct OwnedEdit {
    pub(super) model: String,
    pub(super) prompt: Option<String>,
    pub(super) images: Vec<ImageFile>,
    pub(super) mask: Option<ImageFile>,
    pub(super) optional_params: ImageParams,
    pub(super) litellm_params: ImageParams,
    pub(super) extra_headers: Option<ImageHeaders>,
    pub(super) api_key: Option<SecretString>,
    pub(super) api_base: Option<String>,
    pub(super) timeout: Duration,
}

impl OwnedEdit {
    // every branch but bedrock gets the call's timeout or REQUEST_TIMEOUT from B999, so a missing one is a bug upstream of the send
    pub(super) fn new(request: &ImageEditSendRequest<'_>) -> Result<Self, ImageEditError> {
        let seconds = request.timeout.ok_or_else(|| {
            ImageEditError::Invalid(String::from("the image edit handler needs a timeout"))
        })?;
        let timeout = Duration::try_from_secs_f64(seconds)
            .map_err(|_invalid| ImageEditError::InvalidTimeout { seconds })?;
        Ok(Self {
            model: request.model.to_owned(),
            prompt: request.prompt.map(str::to_owned),
            images: request.images.to_vec(),
            mask: request.mask.cloned(),
            optional_params: request.optional_params.clone(),
            litellm_params: request.litellm_params.clone(),
            extra_headers: request.extra_headers.cloned(),
            api_key: request.api_key.map(SecretString::from),
            api_base: request.api_base.map(str::to_owned),
            timeout,
        })
    }
}

// llm_http_handler.async_image_edit_handler with the provider's config, over the route's pooled client
pub(super) async fn handled<Config>(
    calls: &ImageCalls,
    config: &Config,
    edit: &OwnedEdit,
) -> Result<ImageResponse, ImageEditError>
where
    Config: BaseImageEditConfig,
    ImageEditError: From<Config::Error>,
{
    let redactor = &calls.executor.redactor;
    let mut state = logging_state(
        redactor,
        "aimage_edit",
        &edit.model,
        "",
        &edit.litellm_params,
    )
    .map_err(|source| ImageEditError::Raised(source.to_string()))?;
    let env = ServerProcessor::env(redactor);
    let mut log = LogContext {
        state: &mut state,
        env: &env,
    };
    let deps = ImageEditDeps {
        config,
        source: &ProxiedSource {
            client: calls.executor.client.clone(),
        },
        supplied: None,
    };
    // the handler's transforms take one image; the configs that send more hold the list themselves
    let call = HandlerCall {
        model: &edit.model,
        prompt: edit.prompt.as_deref(),
        image: edit.images.first(),
        optional_params: &edit.optional_params,
        litellm_params: &edit.litellm_params,
        extra_headers: edit.extra_headers.as_ref(),
        timeout: edit.timeout,
    };
    let outcome = async_image_edit_handler(&deps, &call, &mut log).await;
    outcome.map(|answer| answer.response).map_err(raised)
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
