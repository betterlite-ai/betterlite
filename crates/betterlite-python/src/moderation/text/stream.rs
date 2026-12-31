use super::{Output, internal_failure};
use crate::moderation::convert::NativeTextErrorPayload;
use crate::moderation::error::{CallFacts, CallFailure, RawSource, provider_failure};
use crate::moderation::session::TextSession;
use ::http::HeaderMap;
use betterlite_config::api::responses_stream_primitives::loads_stream_duration_settings;
use betterlite_error::error::class_message;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider};
use betterlite_openai::text_completion_execution::failure::CompletionFailure;
use betterlite_openai::text_completion_execution::{
    CompletionSend, http, log::TracingCompletionLog, request::prepared::PreparedText,
};
use betterlite_openai::text_completion_transport::{
    error::{ErrorSource, ErrorStatus, TextCompletionError, TextCompletionFailure},
    sdk::SdkError,
    stream::{StreamState, TEXT_COMPLETION_PROVIDER, next_chunk},
};
use betterlite_redact::secret::Redactor;
use betterlite_router::chat_stream_fallback::ports::mid_stream_failure;
use betterlite_streaming::provider_chunk_decode::error::ProviderChunkError::Shape;
use betterlite_streaming::stream_chunk_shaping::{StreamShapeError, records::StreamChunk};
use std::mem;
use std::time::{Duration, Instant};
use tokio::time::timeout;

// SecretHeaders has already discarded repeated fields, but the SDK source still owns the original response.
pub(crate) fn status_headers(error: &TextCompletionError) -> Option<&HeaderMap> {
    if let ErrorSource::Sdk(source) = error.source.as_ref()
        && let SdkError::Status(details) = source.as_ref()
    {
        return Some(&details.headers);
    }
    None
}

// handler.py wraps a failed create() in OpenAIError with status 500 unless it has one; a raw status error keeps the body the SDK parsed
pub(super) fn refused(
    failure: TextCompletionFailure,
    named: &CallFacts<'_>,
    redactor: &Redactor,
) -> (CallFailure, Failure) {
    let mut error = match failure {
        TextCompletionFailure::Wrapped(error) => error,
        TextCompletionFailure::Raw(SdkError::Status(mut details)) => {
            let body = details.response(redactor);
            let completion = CompletionFailure {
                message: details.message,
                status: details.status.unwrap_or(500),
                error_type: details.error_type,
                param: details.param,
            };
            let mapped = provider_failure(&RawSource::Completion(&completion), named, redactor);
            let mut payload = NativeTextErrorPayload::from_class(&mapped.0);
            payload.set_body(&mapped.0, body);
            payload.set_headers(&details.headers);
            payload.provider_status = details.status;
            return (mapped, Box::new(payload));
        }
        TextCompletionFailure::Raw(source) => TextCompletionError {
            status: ErrorStatus::Null,
            message: source.to_string(),
            headers: None,
            source: Box::new(ErrorSource::Sdk(Box::new(source))),
        },
    };
    let status = provider_status(error.status);
    if error.status == ErrorStatus::Missing {
        error.status = ErrorStatus::Code(500);
    }
    let mapped = provider_failure(&RawSource::Stream(&error), named, redactor);
    let mut payload = NativeTextErrorPayload::from_class(&mapped.0);
    payload.provider_status = status;
    set_headers(&mut payload, error);
    (mapped, Box::new(payload))
}

fn set_headers(payload: &mut NativeTextErrorPayload, error: TextCompletionError) {
    if let Some(headers) = status_headers(&error) {
        payload.set_headers(headers);
    } else {
        payload.response_headers = error.headers.map(|fields| fields.0.into_iter().collect());
    }
}

// The inner stream maps the raw failure as text-completion-openai, then handler.py's OpenAIError hands that status to the caller's mapping
pub(super) fn caught(
    error: &TextCompletionError,
    first: bool,
    named: &CallFacts<'_>,
    redactor: &Redactor,
) -> Failure {
    let inner = CallFacts {
        model: named.model,
        provider: TEXT_COMPLETION_PROVIDER,
    };
    // streaming_handler.py raises a repeating chunk as an InternalServerError, whose 500 hides any number in it
    let repeated = matches!(
        error.source.as_ref(),
        ErrorSource::Chunk(Shape {
            source: StreamShapeError::Repetition { .. }
        })
    );
    let mapped = if repeated {
        internal_failure(&redactor.redact_string(&error.message), &inner)
    } else {
        provider_failure(&RawSource::Stream(error), &inner, redactor)
    };
    let provider = Some(inner.provider);
    let class = mid_stream_failure(*mapped.0, String::new(), first, named.model, provider).class;
    let status = class.metadata().status_code;
    let mut payload = remap(named, redactor, status, class_message(&class));
    payload.provider_status = provider_status(error.status).or(repeated.then_some(500));
    payload
}

const fn provider_status(status: ErrorStatus) -> Option<u16> {
    match status {
        ErrorStatus::Code(code) => Some(code),
        ErrorStatus::Missing | ErrorStatus::Null => None,
    }
}

fn wrapper(deployment: &ChatDeployment, asynchronous: bool) -> (String, &str) {
    let original = &deployment.litellm_model;
    if asynchronous {
        return (original.clone(), "openai");
    }
    match &deployment.provider {
        Provider::OpenAi { model } => (format!("{TEXT_COMPLETION_PROVIDER}/{model}"), "openai"),
        Provider::Unsupported { model } => {
            (original.clone(), model.split('/').next().unwrap_or(model))
        }
    }
}

pub(crate) fn prepare(
    session: &TextSession,
    deployment: &ChatDeployment,
    request: PreparedText,
) -> Result<http::PendingStream, TextCompletionFailure> {
    let call = CompletionSend {
        deployment,
        streamed: true,
        request,
        redactor: &session.redactor,
        logger: &mut TracingCompletionLog,
    };
    http::prepare_stream(&session.executor, call)
}

type Failure = Box<NativeTextErrorPayload>;
enum Source {
    Opening(http::PendingStream),
    Reading(Box<StreamState<TextCompletionError>>, Instant, Instant),
    Failed(Failure),
    Done,
}

pub(crate) struct Reader {
    pub(crate) model: String,
    pub(crate) provider: String,
    source: Source,
    limits: Limits,
    first: bool,
    include_usage: bool,
    output: Output,
}
struct Limits {
    redactor: Redactor,
    deadline: Duration,
    longest: Option<f64>,
}
impl Reader {
    pub(crate) fn new(
        session: &TextSession,
        deployment: &ChatDeployment,
        transport: PreparedText,
    ) -> Result<Self, CallFailure> {
        let request = &transport.request;
        let (model, provider) = wrapper(deployment, request.acompletion);
        let facts = &CallFacts {
            model: &model,
            provider,
        };
        let settings = loads_stream_duration_settings(&session.environment)
            .map_err(|error| internal_failure(&error, facts))?;
        let deadline = Duration::try_from_secs_f64(request.timeout).unwrap_or(Duration::MAX);
        let options = request.optional_params.get("stream_options");
        let usage = options.and_then(|value| value.get("include_usage"));
        let include_usage = usage.is_some_and(|flag| flag.as_bool() == Some(true));
        let pending = prepare(session, deployment, transport)
            .map_err(|failure| refused(failure, facts, &session.redactor).0)?;
        Ok(Self {
            model,
            provider: provider.to_owned(),
            source: Source::Opening(pending),
            first: true,
            limits: Limits {
                redactor: session.redactor.clone(),
                deadline,
                longest: settings.max_streaming_duration_seconds,
            },
            include_usage,
            output: Output::default(),
        })
    }

    pub(crate) async fn next_text(&mut self) -> Result<Option<String>, Failure> {
        let facts = CallFacts {
            model: &self.model,
            provider: &self.provider,
        };
        let chunk = loop {
            let item = self.limits.read(&mut self.source, &facts, self.first).await;
            let Some(result) = item.transpose() else {
                break self.output.finish.take();
            };
            let output = &mut self.output;
            let usage = self.include_usage;
            match result.and_then(|part| output.push(part, usage, &facts).map_err(Failure::from)) {
                Ok(None) => continue,
                Ok(Some(chunk)) => break Some(chunk),
                Err(error) => {
                    let Some(last) = self.output.finish.take() else {
                        self.source = Source::Done;
                        return Err(error);
                    };
                    self.source = Source::Failed(error);
                    break Some(last);
                }
            }
        };
        self.first = false;
        chunk
            .map(|part| Output::encode(part, &facts))
            .transpose()
            .map_err(Failure::from)
    }
}
impl Limits {
    async fn read(
        &self,
        source: &mut Source,
        facts: &CallFacts<'_>,
        first: bool,
    ) -> Result<Option<StreamChunk>, Failure> {
        let timed_out = |message| remap(facts, &self.redactor, 408, message);
        let (mut stream, started, opened) = match mem::replace(source, Source::Done) {
            Source::Opening(pending) => {
                let sent = Instant::now();
                let result = timeout(self.deadline, pending)
                    .await
                    .map_err(|_elapsed| timed_out("Request timed out.".to_owned()))?;
                let state = result.map_err(|error| refused(error, facts, &self.redactor).1)?;
                (Box::new(state), sent, Instant::now())
            }
            Source::Reading(stream, started, opened) => (stream, started, opened),
            Source::Failed(error) => return Err(error),
            Source::Done => return Ok(None),
        };
        if let Some(message) = duration_error(self.longest, opened.elapsed().as_secs_f64()) {
            return Err(timed_out(message));
        }
        let left = self.deadline.saturating_sub(started.elapsed());
        let Ok(item) = timeout(left, next_chunk(&mut stream)).await else {
            return Err(timed_out("Request timed out.".to_owned()));
        };
        let chunk = item
            .transpose()
            .map_err(|error| caught(&error, first, facts, &self.redactor))?;
        if chunk.is_some() {
            *source = Source::Reading(stream, started, opened);
        }
        Ok(chunk)
    }
}
fn remap(facts: &CallFacts<'_>, redactor: &Redactor, status: u16, message: String) -> Failure {
    let failure = CompletionFailure {
        status,
        error_type: None,
        param: None,
        message,
    };
    let raw = RawSource::Completion(&failure);
    Failure::from(provider_failure(&raw, facts, redactor))
}

pub(super) fn duration_error(longest: Option<f64>, elapsed: f64) -> Option<String> {
    let limit = longest.filter(|seconds| elapsed > *seconds)?;
    Some(format!(
        "Stream exceeded max streaming duration of {limit:?}s (elapsed {elapsed:.1}s)"
    ))
}
