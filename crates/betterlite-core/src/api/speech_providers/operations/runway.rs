use std::collections::BTreeMap;
use std::future::{Future, ready};

use betterlite_config::sections::speech_call::Settings;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_openai::credentials::LiteLlmGlobals;
use betterlite_openai::files::records::BinaryContent;
use betterlite_openai::files::stream::flatten_headers;
use betterlite_openai::speech::result::SpeechTransport;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use http::HeaderMap;
use secrecy::{ExposeSecret, SecretString};
use tokio::time::Instant;

use super::{ProviderSpeechOperations, transport};
use crate::api::api_boundaries::ApiLimits;
use crate::api::runway::speech::dispatch::{
    DispatchCall, DispatchEnvironment, HandlerFailure, HandlerRequest, TextToSpeechHandler,
    dispatch_text_to_speech,
};
use crate::api::runway::speech::error::RunwaySpeechError;
use crate::api::runway::speech::request::speech_request;
use crate::api::runway::speech::response::RunwaySpeechTransform;
use crate::api::runway::tasks::TaskKind;
use crate::api::runway::tasks::error::RunwayTaskError;
use crate::api::runway::tasks::poll::{MonotonicClock, TaskTransport};
use crate::api::runway::tasks::settings::RunwaySettings;
use crate::api::runway::video_lifecycle::artifact::ArtifactTransport;
use crate::api::speech_call::error::SpeechCallError;
use crate::api::speech_call::operations::SpeechOperation;

const API_BASE_VARIABLE: [&str; 1] = ["RUNWAYML_API_BASE"];
const KEY_VARIABLES: [&str; 2] = ["RUNWAYML_API_SECRET", "RUNWAYML_API_KEY"];
const IMPORT_VARIABLES: [&str; 2] = ["RUNWAYML_DEFAULT_API_VERSION", "RUNWAYML_POLLING_TIMEOUT"];

// the base and key dispatch_text_to_speech writes into litellm_params for the handler
struct Resolved {
    api_base: String,
    api_key: Option<SecretString>,
}

// the handler call only hands the resolved pair back; the submission goes out once the dispatch returns
struct Resolution;

impl TextToSpeechHandler for Resolution {
    type Output = Resolved;

    fn text_to_speech(
        &mut self,
        request: HandlerRequest<'_>,
    ) -> impl Future<Output = Result<Resolved, HandlerFailure>> + Send {
        ready(Ok(Resolved {
            api_base: request.api_base.to_owned(),
            api_key: request.api_key.cloned(),
        }))
    }
}

// dispatch_text_to_speech, the handler's task submission, then the transform's task poll and audio download
pub(super) async fn speech<T>(
    operation: &SpeechOperation<'_>,
    deps: &ProviderSpeechOperations<'_, T>,
) -> Result<BinaryContent, SpeechCallError>
where
    T: SpeechTransport + TaskTransport + ArtifactTransport + Sync,
{
    let runway = settings(operation, deps).await?;
    let resolved = resolve(operation, deps.settings, &runway).await?;
    let api_key = match resolved.api_key {
        Some(key) => Some(key),
        // validate_environment asks both names again when the dispatch resolved no key
        None => deps
            .secrets
            .first_str(&KEY_VARIABLES)
            .await
            .map_err(|source| SpeechCallError::Internal {
                message: source.to_string(),
            })?,
    };
    let headers = submission_headers(operation, &runway, api_key.as_ref())?;
    let request = submission(operation, &runway, &resolved.api_base, headers.clone())?;
    let deadline = request.deadline;
    let created = transport::buffered(transport::send(deps.transport, request).await?).await?;
    RunwaySpeechTransform {
        transport: deps.transport,
        clock: &MonotonicClock {
            origin: Instant::now(),
        },
        settings: &runway,
        limits: ApiLimits::default(),
        deadline,
    }
    .transform(&created, &flatten_headers(&headers))
    .await
    .map_err(|source| failure(&source))
}

// the text_to_speech handler's POST: speech_request's dict_body to the speech endpoint under the resolved base
fn submission(
    operation: &SpeechOperation<'_>,
    runway: &RunwaySettings,
    api_base: &str,
    headers: HeaderMap,
) -> Result<OutboundRequest, SpeechCallError> {
    let body = speech_request(
        &operation.model,
        &operation.input,
        &operation.optional_params,
        &flatten_headers(&headers),
    );
    let json = serde_json::to_vec(&body.dict_body).map_err(|source| SpeechCallError::Internal {
        message: source.to_string(),
    })?;
    let url = runway.endpoint(TaskKind::Speech, Some(api_base));
    transport::request(
        operation.timeout_seconds,
        &url,
        headers,
        RequestBody::Json(json),
    )
}

// the names LiteLLM's chains reach at the call, read through LiveSecrets, and the two it read once at import
async fn settings<T>(
    operation: &SpeechOperation<'_>,
    deps: &ProviderSpeechOperations<'_, T>,
) -> Result<RunwaySettings, SpeechCallError>
where
    T: Sync,
{
    let mut answers = BTreeMap::new();
    for name in IMPORT_VARIABLES {
        if let Some(value) = deps.environment.get(name) {
            answers.insert(name.to_owned(), value.clone());
        }
    }
    let params_base = operation.litellm_params.get("api_base");
    let bases = [
        operation.api_base.as_deref(),
        params_base.and_then(|value| value.as_str()),
        deps.settings.api_base.as_deref(),
    ];
    if bases.into_iter().flatten().all(str::is_empty) {
        first_answer(deps.secrets, &API_BASE_VARIABLE, &mut answers).await?;
    }
    let params_key = operation.litellm_params.get("api_key");
    let keys = [
        operation.api_key.as_ref().map(ExposeSecret::expose_secret),
        params_key.and_then(|value| value.as_str()),
        deps.settings
            .api_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
    ];
    if keys.into_iter().flatten().all(str::is_empty) {
        first_answer(deps.secrets, &KEY_VARIABLES, &mut answers).await?;
    }
    RunwaySettings::load(&answers).map_err(|source| failure(&RunwaySpeechError::Task(source)))
}

// get_secret_str(A) or get_secret_str(B), the answer kept under the name that gave it
async fn first_answer(
    secrets: &LiveSecrets,
    names: &[&str],
    answers: &mut BTreeMap<String, String>,
) -> Result<(), SpeechCallError> {
    for name in names {
        let answer =
            secrets
                .secret_str(name)
                .await
                .map_err(|source| SpeechCallError::Internal {
                    message: source.to_string(),
                })?;
        if let Some(secret) = answer {
            answers.insert((*name).to_owned(), secret.expose_secret().to_owned());
            return Ok(());
        }
    }
    Ok(())
}

async fn resolve(
    operation: &SpeechOperation<'_>,
    settings: &Settings,
    runway: &RunwaySettings,
) -> Result<Resolved, SpeechCallError> {
    let globals = LiteLlmGlobals {
        api_base: settings.api_base.clone(),
        api_key: settings.api_key.clone(),
        openai_key: settings.openai_key.clone(),
        organization: settings.organization.clone(),
    };
    let environment = DispatchEnvironment {
        globals: &globals,
        settings: runway,
    };
    let call = DispatchCall {
        model: &operation.model,
        input: &operation.input,
        voice: operation.voice.as_ref(),
        optional_params: &operation.optional_params,
        litellm_params: operation.litellm_params.clone(),
        api_base: operation.api_base.clone(),
        api_key: operation.api_key.clone(),
        timeout_seconds: operation.timeout_seconds,
        extra_headers: operation.extra_headers.as_ref(),
        aspeech: operation.aspeech,
        environment: &environment,
    };
    dispatch_text_to_speech(call, &mut Resolution)
        .await
        .map_err(|source| failure(&source))
}

// validate_environment over a copy of the caller's extra_headers, then the handler lays those back over it
fn submission_headers(
    operation: &SpeechOperation<'_>,
    runway: &RunwaySettings,
    api_key: Option<&SecretString>,
) -> Result<HeaderMap, SpeechCallError> {
    let given = transport::header_map(&transport::extra_headers(operation)?)?;
    let mut headers = runway
        .authenticate(TaskKind::Speech, &given, api_key)
        .map_err(|source| failure(&RunwaySpeechError::Task(source)))?;
    for (name, value) in &given {
        headers.insert(name.clone(), value.clone());
    }
    Ok(headers)
}

// the class each failure raises in LiteLLM: ValueError for a task that ends badly, httpx's own for the poll and download
fn failure(error: &RunwaySpeechError) -> SpeechCallError {
    let class = match error {
        RunwaySpeechError::Submission { status, source, .. } => {
            return SpeechCallError::Provider {
                status: *status,
                message: format!("Error parsing RunwayML TTS response: {source}"),
                error_type: None,
                param: None,
                code: None,
            };
        }
        RunwaySpeechError::Task(task) => task_class(task),
        RunwaySpeechError::MissingTaskId
        | RunwaySpeechError::MissingAudioUrl
        | RunwaySpeechError::AudioUrlNotString => "ValueError",
        RunwaySpeechError::Download(_) => "APIConnectionError",
        RunwaySpeechError::DownloadStatus { .. } => "HTTPStatusError",
        RunwaySpeechError::AudioUrl(_)
        | RunwaySpeechError::InvalidOption { .. }
        | RunwaySpeechError::Handler { .. } => "Exception",
    };
    SpeechCallError::Sdk {
        class,
        message: error.to_string(),
    }
}

const fn task_class(error: &RunwayTaskError) -> &'static str {
    match error {
        RunwayTaskError::MissingCredentials
        | RunwayTaskError::Failed { .. }
        | RunwayTaskError::Cancelled { .. }
        | RunwayTaskError::UnknownStatus { .. } => "ValueError",
        RunwayTaskError::TimedOut { .. } => "TimeoutError",
        RunwayTaskError::Transport(_) => "APIConnectionError",
        RunwayTaskError::HttpStatus { .. } => "HTTPStatusError",
        RunwayTaskError::Decode { .. }
        | RunwayTaskError::TrailingBytes(_)
        | RunwayTaskError::TooLarge { .. } => "JSONDecodeError",
        RunwayTaskError::Environment { .. }
        | RunwayTaskError::InvalidHeader(_)
        | RunwayTaskError::TaskUrl(_)
        | RunwayTaskError::TaskId(_) => "Exception",
    }
}
