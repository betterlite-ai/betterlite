use std::collections::BTreeMap;

use betterlite_http::proxy::outbound::text_headers;
use betterlite_openai::credentials::LiteLlmGlobals;
use betterlite_openai::files::records::BinaryContent;
use betterlite_openai::speech::result::SpeechTransport;
use secrecy::ExposeSecret as _;
use tokio::time::{Instant, timeout};

use super::{
    ProviderSpeechOperations, call_base, call_key, extra_headers, json_request, lookup,
    provider_error, submit,
};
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

pub(super) async fn send<T>(
    operations: &ProviderSpeechOperations<'_, T>,
    operation: SpeechOperation<'_>,
) -> Result<BinaryContent, SpeechCallError>
where
    T: SpeechTransport + TaskTransport + ArtifactTransport,
{
    let globals = LiteLlmGlobals {
        api_base: operations.settings.api_base.clone(),
        api_key: operations.settings.api_key.clone(),
        openai_key: None,
        organization: None,
    };
    let settings = live_settings(operations, &operation).await?;
    let call = DispatchCall {
        model: &operation.model,
        input: &operation.input,
        voice: operation.voice.as_ref(),
        optional_params: &operation.optional_params,
        litellm_params: operation.litellm_params,
        api_base: operation.api_base,
        api_key: operation.api_key,
        timeout_seconds: operation.timeout_seconds,
        extra_headers: operation.extra_headers.as_ref(),
        aspeech: operation.aspeech,
        environment: &DispatchEnvironment {
            globals: &globals,
            settings: &settings,
        },
    };
    let mut handler = Handler {
        transport: operations.transport,
        settings: &settings,
    };
    dispatch_text_to_speech(call, &mut handler)
        .await
        .map_err(|error| failure(&error))?
}

async fn live_settings<T>(
    operations: &ProviderSpeechOperations<'_, T>,
    operation: &SpeechOperation<'_>,
) -> Result<RunwaySettings, SpeechCallError> {
    let secrets = operations.secrets;
    // These are import-time constants in LiteLLM, outside the secret-manager chain.
    let imported: BTreeMap<String, String> = {
        let environment = secrets.environment.lock().await;
        ["RUNWAYML_DEFAULT_API_VERSION", "RUNWAYML_POLLING_TIMEOUT"]
            .into_iter()
            .filter_map(|name| Some((name.to_owned(), environment.get(name)?.clone())))
            .collect()
    };
    let mut settings = RunwaySettings::load(&imported)
        .map_err(|error| failure(&RunwaySpeechError::Task(error)))?;
    let global_base = operations
        .settings
        .api_base
        .as_deref()
        .filter(|base| !base.is_empty());
    if call_base(operation).or(global_base).is_none() {
        let base = lookup(secrets, &["RUNWAYML_API_BASE"]).await?;
        if let Some(value) = base {
            value.expose_secret().clone_into(&mut settings.api_base);
        }
    }
    let global_key = operations
        .settings
        .api_key
        .as_ref()
        .filter(|key| !key.expose_secret().is_empty());
    if call_key(operation).as_ref().or(global_key).is_none() {
        settings.api_key = lookup(secrets, &["RUNWAYML_API_SECRET", "RUNWAYML_API_KEY"]).await?;
    }
    Ok(settings)
}

struct Handler<'deps, T> {
    transport: &'deps T,
    settings: &'deps RunwaySettings,
}

impl<T> TextToSpeechHandler for Handler<'_, T>
where
    T: SpeechTransport + TaskTransport + ArtifactTransport,
{
    // Preserve the typed speech failure across dispatch instead of flattening it into a handler message.
    type Output = Result<BinaryContent, SpeechCallError>;

    async fn text_to_speech(
        &mut self,
        request: HandlerRequest<'_>,
    ) -> Result<Self::Output, HandlerFailure> {
        Ok(self.synthesize(&request).await)
    }
}

impl<T> Handler<'_, T>
where
    T: SpeechTransport + TaskTransport + ArtifactTransport,
{
    async fn synthesize(
        &self,
        call: &HandlerRequest<'_>,
    ) -> Result<BinaryContent, SpeechCallError> {
        let extra = extra_headers(call.extra_headers)?;
        let headers = self
            .settings
            .authenticate(TaskKind::Speech, &extra, call.api_key)
            .map_err(|error| failure(&RunwaySpeechError::Task(error)))?;
        let original = text_headers(&headers);
        let body = speech_request(call.model, call.input, call.optional_params, &original)
            .dict_body
            .ok_or_else(|| SpeechCallError::Internal {
                message: String::from("the Runway speech request has no JSON body"),
            })?;
        let url = self
            .settings
            .endpoint(TaskKind::Speech, Some(call.api_base));
        let request = json_request(call.timeout_seconds, &url, headers, &body)?;
        let deadline = request.deadline;
        let submission = submit(self.transport, request).await?;
        let transform = RunwaySpeechTransform {
            transport: self.transport,
            clock: &MonotonicClock {
                origin: Instant::now(),
            },
            settings: self.settings,
            limits: ApiLimits::default(),
            deadline,
        };
        timeout(deadline, transform.transform(&submission, &original))
            .await
            .map_err(|_elapsed| SpeechCallError::Sdk {
                class: "TimeoutError",
                message: String::from("RunwayML TTS task polling timed out"),
            })?
            .map_err(|error| failure(&error))
    }
}

fn failure(error: &RunwaySpeechError) -> SpeechCallError {
    let message = error.to_string();
    let class = match error {
        RunwaySpeechError::Submission { status, .. }
        | RunwaySpeechError::DownloadStatus { status }
        | RunwaySpeechError::Task(RunwayTaskError::HttpStatus { status }) => {
            return provider_error(*status, message);
        }
        RunwaySpeechError::Task(RunwayTaskError::TimedOut { .. }) => "TimeoutError",
        RunwaySpeechError::Download(_) | RunwaySpeechError::Task(RunwayTaskError::Transport(_)) => {
            "APIConnectionError"
        }
        RunwaySpeechError::MissingTaskId
        | RunwaySpeechError::MissingAudioUrl
        | RunwaySpeechError::AudioUrlNotString
        | RunwaySpeechError::AudioUrl(_)
        | RunwaySpeechError::InvalidOption { .. }
        | RunwaySpeechError::Handler { .. }
        | RunwaySpeechError::Task(
            RunwayTaskError::Environment { .. }
            | RunwayTaskError::MissingCredentials
            | RunwayTaskError::InvalidHeader(_)
            | RunwayTaskError::TaskUrl(_)
            | RunwayTaskError::TaskId(_)
            | RunwayTaskError::Decode { .. }
            | RunwayTaskError::TrailingBytes(_)
            | RunwayTaskError::TooLarge { .. }
            | RunwayTaskError::Failed { .. }
            | RunwayTaskError::Cancelled { .. }
            | RunwayTaskError::UnknownStatus { .. },
        ) => "ValueError",
    };
    SpeechCallError::Sdk { class, message }
}
