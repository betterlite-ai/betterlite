use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_error::dispatch::{DispatchInput, RawException, dispatch};
use betterlite_error::error::ErrorClass;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody, text_headers};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_openai::credentials::LiteLlmGlobals;
use betterlite_openai::files::records::BinaryContent;
use betterlite_openai::speech::result::SpeechTransport;
use betterlite_redact::secret::Redactor;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use http::header::AUTHORIZATION;
use http::{HeaderMap, Method};
use secrecy::ExposeSecret as _;
use tokio::time::Instant;
use url::Url;

use super::{
    ProviderSpeechOperations, SpeechClients, call_base, call_key, extra_headers, json_request,
    lookup, provider_error, submit,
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
use crate::api::speech_providers::runway_config::version_header;

const KEY_NAMES: &[&str] = &["RUNWAYML_API_SECRET", "RUNWAYML_API_KEY"];
// Bound a continuously trickling response separately from the client's resettable read timeout.
const GET_DEADLINE: Duration = Duration::from_mins(100);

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
        secrets: operations.secrets,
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
) -> Result<RunwaySettings, SpeechCallError>
where
    T: Sync,
{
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
        settings.api_key = lookup(secrets, KEY_NAMES).await?;
    }
    Ok(settings)
}

struct Handler<'deps, T> {
    secrets: &'deps LiveSecrets,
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
    async fn headers(&self, call: &HandlerRequest<'_>) -> Result<HeaderMap, SpeechCallError> {
        // Validation repeats the lookup only when dispatch could not resolve a credential.
        let retry = if call.api_key.is_none() {
            lookup(self.secrets, KEY_NAMES).await?
        } else {
            None
        };
        let mut headers = self
            .settings
            .authenticate(
                TaskKind::Speech,
                &HeaderMap::new(),
                call.api_key.or(retry.as_ref()),
            )
            .map_err(|error| failure(&RunwaySpeechError::Task(error)))?;
        headers.extend(extra_headers(call.extra_headers)?);
        version_header(&mut headers, call.extra_headers, &self.settings.api_version)
            .map_err(|error| failure(&RunwaySpeechError::Task(error)))?;
        if let Some(bearer) = headers.get_mut(AUTHORIZATION) {
            bearer.set_sensitive(true);
        }
        Ok(headers)
    }

    async fn synthesize(
        &self,
        call: &HandlerRequest<'_>,
    ) -> Result<BinaryContent, SpeechCallError> {
        let headers = self.headers(call).await?;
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
        let submission = submit(self.transport, request, "runwayml").await?;
        let transform = RunwaySpeechTransform {
            transport: self.transport,
            clock: &MonotonicClock {
                origin: Instant::now(),
            },
            settings: self.settings,
            limits: ApiLimits::default(),
            deadline: GET_DEADLINE,
        };
        transform
            .transform(&submission, &original)
            .await
            .map_err(|error| failure(&error))
    }
}

fn failure(error: &RunwaySpeechError) -> SpeechCallError {
    let mut message = error.to_string();
    let class = match error {
        RunwaySpeechError::Submission { status, .. } => return provider_error(*status, message),
        // Poll and download use raise_for_status outside the submission exception handler.
        RunwaySpeechError::DownloadStatus { .. }
        | RunwaySpeechError::Task(RunwayTaskError::HttpStatus { .. }) => "HTTPStatusError",
        RunwaySpeechError::Task(RunwayTaskError::TimedOut { .. }) => "TimeoutError",
        RunwaySpeechError::Download(transport)
        | RunwaySpeechError::Task(RunwayTaskError::Transport(transport)) => {
            if let TransportError::Deadline(source) = transport
                && source.url().is_some_and(|url| url.scheme() == "https")
            {
                "The read operation timed out".clone_into(&mut message);
            }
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

#[must_use]
pub fn map_failure(class: &str, message: &str, model: &str, redactor: &Redactor) -> ErrorClass {
    let raw = RawException {
        model: model.to_owned(),
        custom_llm_provider: String::from("runwayml"),
        error_str: message.to_owned(),
        status_code: None,
        status_code_is_synthesized: false,
        message: None,
        body: None,
        exception_type: class.to_owned(),
    };
    dispatch(&DispatchInput::Raw(Box::new(raw)), redactor)
}

impl<Fresh> TaskTransport for SpeechClients<'_, Fresh>
where
    Fresh: Sync,
{
    async fn get(&self, url: Url, headers: HeaderMap) -> Result<UpstreamResponse, TransportError> {
        let request = OutboundRequest {
            method: Method::GET,
            url,
            query: Vec::new(),
            headers,
            body: RequestBody::Empty,
            deadline: GET_DEADLINE,
        };
        self.fetch(request, self.tasks.limits.body_bytes).await
    }
}

impl<Fresh> ArtifactTransport for SpeechClients<'_, Fresh>
where
    Fresh: Sync,
{
    async fn fetch(
        &self,
        request: OutboundRequest,
        max_bytes: usize,
    ) -> Result<UpstreamResponse, TransportError> {
        let reply = self.tasks.send_following(request).await?;
        // A body timeout lacks the URL that the initial request error carries.
        let url = reply.response.url().clone();
        reply.buffered(max_bytes).await.map_err(|error| {
            if let TransportError::Deadline(source) = error {
                TransportError::Deadline(source.with_url(url))
            } else {
                error
            }
        })
    }
}
