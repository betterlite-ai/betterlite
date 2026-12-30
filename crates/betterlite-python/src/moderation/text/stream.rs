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
use betterlite_openai::text_completion_transport::error::{
    ErrorSource, ErrorStatus, TextCompletionError, TextCompletionFailure,
};
use betterlite_openai::text_completion_transport::sdk::{SdkError, StatusError};
use betterlite_openai::text_completion_transport::stream::{
    StreamState, TEXT_COMPLETION_PROVIDER, next_chunk,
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
) -> (CallFailure, Box<NativeTextErrorPayload>) {
    let error = match failure {
        TextCompletionFailure::Wrapped(mut error) => {
            if error.status == ErrorStatus::Missing {
                error.status = ErrorStatus::Code(500);
            }
            error
        }
        TextCompletionFailure::Raw(SdkError::Status(details)) => {
            return status_failure(*details, named, redactor);
        }
        TextCompletionFailure::Raw(source) => TextCompletionError {
            status: ErrorStatus::Missing,
            message: source.to_string(),
            headers: None,
            source: Box::new(ErrorSource::Sdk(Box::new(source))),
        },
    };
    let mapped = provider_failure(&RawSource::Stream(&error), named, redactor);
    let mut payload = NativeTextErrorPayload::from_class(&mapped.0);
    if let Some(headers) = status_headers(&error) {
        payload.set_headers(headers);
    } else {
        payload.response_headers = error.headers.map(|fields| fields.0.into_iter().collect());
    }
    (mapped, Box::new(payload))
}

fn status_failure(
    details: StatusError,
    named: &CallFacts<'_>,
    redactor: &Redactor,
) -> (CallFailure, Box<NativeTextErrorPayload>) {
    let completion = CompletionFailure {
        message: details.stream_message(),
        status: details.status.unwrap_or(500),
        error_type: details.error_type,
        param: details.param,
    };
    let mapped = provider_failure(&RawSource::Completion(&completion), named, redactor);
    let mut payload = NativeTextErrorPayload::from_class(&mapped.0);
    payload.set_body(&mapped.0, redactor.redact_string(&details.message));
    payload.set_headers(&details.headers);
    (mapped, Box::new(payload))
}

// The inner stream maps the raw failure as text-completion-openai, then handler.py's OpenAIError hands that status to the caller's mapping
pub(super) fn caught(
    error: &TextCompletionError,
    first: bool,
    named: &CallFacts<'_>,
    redactor: &Redactor,
) -> CallFailure {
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
    let provider = Some(TEXT_COMPLETION_PROVIDER);
    let class = mid_stream_failure(*mapped.0, String::new(), first, named.model, provider).class;
    let failure = CompletionFailure {
        status: class.metadata().status_code,
        error_type: None,
        param: None,
        message: class_message(&class),
    };
    provider_failure(&RawSource::Completion(&failure), named, redactor)
}

fn wrapper(deployment: &ChatDeployment, asynchronous: bool) -> (String, &str) {
    let requested = &deployment.litellm_model;
    if asynchronous {
        return (requested.clone(), "openai");
    }
    match &deployment.provider {
        Provider::OpenAi { model } => (format!("text-completion-openai/{model}"), "openai"),
        Provider::Unsupported { model } => {
            let provider = model
                .split_once('/')
                .map_or(model.as_str(), |(name, _)| name);
            (requested.clone(), provider)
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
        let include_usage = request
            .optional_params
            .get("stream_options")
            .and_then(|options| options.get("include_usage"))
            .is_some_and(|flag| flag.as_bool() == Some(true));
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
            let next = match item {
                Ok(Some(chunk)) => self
                    .output
                    .push(chunk, self.include_usage, &facts)
                    .map_err(Failure::from),
                Ok(None) => break self.output.finish.take(),
                Err(error) => Err(error),
            };
            match next {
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
        let (mut stream, started, opened) = match mem::replace(source, Source::Done) {
            Source::Opening(pending) => {
                let sent = Instant::now();
                let result = timeout(self.deadline, pending)
                    .await
                    .map_err(|_elapsed| self.timed_out(facts, "Request timed out.".to_owned()))?;
                let state = result.map_err(|error| refused(error, facts, &self.redactor).1)?;
                (Box::new(state), sent, Instant::now())
            }
            Source::Reading(stream, started, opened) => (stream, started, opened),
            Source::Failed(error) => return Err(error),
            Source::Done => return Ok(None),
        };
        if let Some(message) = duration_error(self.longest, opened.elapsed().as_secs_f64()) {
            return Err(self.timed_out(facts, message));
        }
        let left = self.deadline.saturating_sub(started.elapsed());
        let Ok(item) = timeout(left, next_chunk(&mut stream)).await else {
            return Err(self.timed_out(facts, "Request timed out.".to_owned()));
        };
        let chunk = item
            .transpose()
            .map_err(|error| caught(&error, first, facts, &self.redactor))?;
        if chunk.is_some() {
            *source = Source::Reading(stream, started, opened);
        }
        Ok(chunk)
    }
    fn timed_out(&self, facts: &CallFacts<'_>, message: String) -> Failure {
        let failure = CompletionFailure {
            status: 408,
            error_type: None,
            param: None,
            message,
        };
        let raw = RawSource::Completion(&failure);
        Failure::from(provider_failure(&raw, facts, &self.redactor))
    }
}

pub(super) fn duration_error(longest: Option<f64>, elapsed: f64) -> Option<String> {
    let limit = longest.filter(|seconds| elapsed > *seconds)?;
    Some(format!(
        "Stream exceeded max streaming duration of {limit:?}s (elapsed {elapsed:.1}s)"
    ))
}
