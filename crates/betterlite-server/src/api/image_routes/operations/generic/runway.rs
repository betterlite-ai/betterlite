use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use betterlite_core::api::image_generation_call::error::{provider_failure, value_failure};
use betterlite_core::api::image_generation_call::operations::{BranchAnswer, GenericRequest};
use betterlite_core::api::runway::images::SUPPORTED_OPENAI_PARAMS;
use betterlite_core::api::runway::images::error::RunwayImageError;
use betterlite_core::api::runway::images::params::request_body;
use betterlite_core::api::runway::images::transform::RunwayImageTransform;
use betterlite_core::api::runway::tasks::TaskKind;
use betterlite_core::api::runway::tasks::error::RunwayTaskError;
use betterlite_core::api::runway::tasks::poll::MonotonicClock;
use betterlite_core::api::runway::tasks::settings::RunwaySettings;
use betterlite_error::dispatch::RawException;
use betterlite_http::proxy::outbound::text_headers;
use betterlite_openai::api::image_contracts::records::{
    ImageHeaders, ImageHttpResponse, ImageParams, ImageResponse,
};
use betterlite_provider::api::image_contracts::error::ImageContractError;
use betterlite_provider::api::image_contracts::generation::{
    BaseImageGenerationConfig, ImageGenerationReply, ImageGenerationRequest,
};
use betterlite_provider::api::image_contracts::shared::{ImageEnvironment, ImageUrlRequest};
use http::HeaderMap;
use secrecy::ExposeSecret as _;
use tokio::time::Instant;

use super::super::super::success::now_seconds;
use super::super::seam::{RouteImageOperations, looked_up, text_param};
use super::generated;

const API_SECRET_NAME: &str = "RUNWAYML_API_SECRET";
const API_KEY_NAME: &str = "RUNWAYML_API_KEY";
const API_BASE_NAME: &str = "RUNWAYML_API_BASE";
// LiteLLM reads these two once at import, from the process environment rather than a secret manager
const IMPORT_TIME_NAMES: [&str; 2] = ["RUNWAYML_DEFAULT_API_VERSION", "RUNWAYML_POLLING_TIMEOUT"];

// RunwayMLImageGenerationConfig behind B2450's handler; its response transform keeps the task reply for the poll after the send
pub(super) struct RunwayGeneration {
    settings: RunwaySettings,
    auth: ImageHeaders,
    submission: Mutex<Option<ImageHttpResponse>>,
}

impl BaseImageGenerationConfig for RunwayGeneration {
    type Error = ImageContractError;

    fn get_supported_openai_params(&self, _model: &str) -> Vec<String> {
        SUPPORTED_OPENAI_PARAMS
            .iter()
            .map(|name| (*name).to_owned())
            .collect()
    }

    // B998 ran the route's Runway mapper before the handler, and the handler never maps again
    fn map_openai_params(
        &self,
        _non_default_params: &ImageParams,
        optional_params: ImageParams,
        _model: &str,
        _drop_params: bool,
    ) -> ImageParams {
        optional_params
    }

    fn get_complete_url(&self, request: ImageUrlRequest<'_>) -> String {
        self.settings.endpoint(TaskKind::Image, request.api_base)
    }

    fn validate_environment(&self, request: ImageEnvironment<'_>) -> ImageHeaders {
        let mut headers = request.headers.clone();
        headers.extend(self.auth.clone());
        headers
    }

    // ast-grep-ignore: no-long-names
    fn transform_image_generation_request(
        &self,
        request: ImageGenerationRequest<'_>,
    ) -> Result<ImageParams, Self::Error> {
        Ok(request_body(
            request.model,
            request.prompt,
            request.optional_params,
        ))
    }

    // ast-grep-ignore: no-long-names
    fn transform_image_generation_response(
        &self,
        reply: ImageGenerationReply<'_>,
    ) -> Result<ImageResponse, Self::Error> {
        // the task poll awaits the network, so the create reply waits here and the route polls once the send returns
        let mut submission = self
            .submission
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *submission = Some(reply.raw_response.clone());
        // ImageResponse() stamps its creation time, which B2450's empty target leaves at zero
        reply.model_response.created = now_seconds();
        Ok(reply.model_response.clone())
    }
}

// the task create through B2450, then the tasks poll of LiteLLM's response transform until the task is done or timed out
pub(super) async fn send(
    operations: &RouteImageOperations<'_>,
    request: &GenericRequest<'_>,
) -> Result<BranchAnswer, Box<RawException>> {
    let config = resolved_config(operations, request).await?;
    let created = generated(operations, request, &config).await?;
    let submission = config
        .submission
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
        .ok_or_else(|| {
            let message = "the RunwayML task reply did not reach the poll";
            Box::new(provider_failure(
                500,
                message,
                request.model.unwrap_or_default(),
                request.provider,
                "Exception",
            ))
        })?;
    let transform = RunwayImageTransform {
        transport: &operations.calls.executor.client,
        clock: &MonotonicClock {
            origin: Instant::now(),
        },
        settings: &config.settings,
    };
    let response = transform
        .transform(&submission, &config.auth, created.response)
        .await
        .map_err(|error| polled(&error, request))?;
    Ok(BranchAnswer {
        response,
        hidden_model: None,
    })
}

// validate_environment reads RUNWAYML_API_SECRET, then RUNWAYML_API_KEY, without a key of the call's own; get_complete_url then reads RUNWAYML_API_BASE without a base
async fn resolved_config(
    operations: &RouteImageOperations<'_>,
    request: &GenericRequest<'_>,
) -> Result<RunwayGeneration, Box<RawException>> {
    let setup = &operations.calls.generation;
    let secrets = &setup.secrets;
    let imported: BTreeMap<String, String> = IMPORT_TIME_NAMES
        .iter()
        .filter_map(|name| Some(((*name).to_owned(), setup.environment.get(*name)?.clone())))
        .collect();
    let mut settings = RunwaySettings::load(&imported)
        .map_err(|error| polled(&RunwayImageError::from(error), request))?;
    let own_key = request
        .api_key
        .filter(|key| !key.expose_secret().is_empty());
    if own_key.is_none() {
        let secret_answer = secrets.secret_str(API_SECRET_NAME).await;
        settings.api_secret = looked_up(secret_answer, request.model, request.provider)?;
        if settings.api_secret.is_none() {
            let key_answer = secrets.secret_str(API_KEY_NAME).await;
            settings.api_key = looked_up(key_answer, request.model, request.provider)?;
        }
    }
    let authenticated = settings
        .authenticate(TaskKind::Image, &HeaderMap::new(), own_key)
        .map_err(|error| polled(&RunwayImageError::from(error), request))?;
    if text_param(request.litellm_params, "api_base").is_none_or(str::is_empty) {
        let base_answer = secrets.secret_str(API_BASE_NAME).await;
        if let Some(base) = looked_up(base_answer, request.model, request.provider)? {
            base.expose_secret().clone_into(&mut settings.api_base);
        }
    }
    Ok(RunwayGeneration {
        settings,
        auth: text_headers(&authenticated),
        submission: Mutex::new(None),
    })
}

// the class of the Python error LiteLLM raises at each step; a create answer that is no task is get_error_class's BaseLLMException with its HTTP status
fn polled(error: &RunwayImageError, request: &GenericRequest<'_>) -> Box<RawException> {
    let message = error.to_string();
    let model = request.model.unwrap_or_default();
    if let Some((status, _headers)) = error.submission_answer() {
        return Box::new(provider_failure(
            status,
            &message,
            model,
            request.provider,
            "BaseLLMException",
        ));
    }
    let class = match error {
        RunwayImageError::Task(RunwayTaskError::TimedOut { .. }) => "TimeoutError",
        RunwayImageError::Task(
            RunwayTaskError::Environment { .. }
            | RunwayTaskError::MissingCredentials
            | RunwayTaskError::Failed { .. }
            | RunwayTaskError::Cancelled { .. }
            | RunwayTaskError::UnknownStatus { .. },
        )
        | RunwayImageError::MissingTaskId
        | RunwayImageError::UnsupportedParameter { .. } => "ValueError",
        RunwayImageError::Task(
            RunwayTaskError::InvalidHeader(_)
            | RunwayTaskError::TaskUrl(_)
            | RunwayTaskError::TaskId(_)
            | RunwayTaskError::Transport(_)
            | RunwayTaskError::HttpStatus { .. }
            | RunwayTaskError::Decode { .. }
            | RunwayTaskError::TrailingBytes(_)
            | RunwayTaskError::TooLarge { .. },
        )
        | RunwayImageError::Submission { .. }
        | RunwayImageError::InvalidSize => "Exception",
    };
    let mut failure = value_failure(&message, request.model, Some(request.provider));
    class.clone_into(&mut failure.exception_type);
    Box::new(failure)
}
