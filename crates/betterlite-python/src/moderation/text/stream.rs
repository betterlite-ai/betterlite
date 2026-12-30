use super::{TextAnswer, collect_stream, internal_failure};
use crate::moderation::convert::NativeTextErrorPayload;
use crate::moderation::error::{CallFacts, CallFailure, RawSource, provider_failure};
use crate::moderation::session::TextSession;
use ::http::HeaderMap;
use betterlite_config::api::responses_stream_primitives::loads_stream_duration_settings;
use betterlite_error::error::ErrorClass::{
    BadRequest, ContentPolicyViolation, InternalServer, RateLimit,
};
use betterlite_error::error::class_message;
use betterlite_error::openai::OpenaiSdkBody;
use betterlite_http::proxy::outbound::text_headers;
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
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_streaming::provider_chunk_decode::error::ProviderChunkError::Shape;
use betterlite_streaming::stream_chunk_shaping::{StreamShapeError, records::StreamChunk};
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

impl NativeTextErrorPayload {
    fn set_headers(&mut self, headers: &HeaderMap) {
        self.response_headers = Some(ResponseHeaders::from(headers).0);
        self.provider_headers = Some(text_headers(headers));
    }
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
        status: details.status.unwrap_or(500),
        error_type: details.error_type,
        param: details.param,
        message: details.message,
    };
    let mapped = provider_failure(&RawSource::Completion(&completion), named, redactor);
    let mut payload = NativeTextErrorPayload::from_class(&mapped.0);
    let body = OpenaiSdkBody {
        kind: completion.error_type,
        param: completion.param,
        code: details.code,
    };
    if matches!(*mapped.0, BadRequest(_) | ContentPolicyViolation(_)) {
        payload.sdk_body = Some(body);
    } else {
        payload.body = matches!(*mapped.0, RateLimit(_) | InternalServer(_)).then_some(body);
    }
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

pub(crate) async fn open(
    session: &TextSession,
    deployment: &ChatDeployment,
    transport: PreparedText,
    routed: bool,
) -> Result<TextAnswer, CallFailure> {
    let (model, provider) = wrapper(deployment, transport.request.acompletion);
    let facts = &CallFacts {
        model: &model,
        provider,
    };
    let redactor = &session.redactor;
    let settings = loads_stream_duration_settings(&session.environment)
        .map_err(|error| internal_failure(&error, facts))?;
    let deadline = Duration::try_from_secs_f64(transport.request.timeout).unwrap_or(Duration::MAX);
    let pending = prepare(session, deployment, transport)
        .map_err(|failure| refused(failure, facts, redactor).0)?;
    let reader = Reader {
        started: Instant::now(),
        deadline,
        longest: settings.max_streaming_duration_seconds,
        named: facts,
        redactor,
    };
    let (chunks, error) = reader.receive(pending, routed).await?;
    Ok(TextAnswer::Chunks {
        chunks,
        model,
        provider: provider.to_owned(),
        error,
    })
}

pub(super) struct Reader<'call> {
    started: Instant,
    deadline: Duration,
    longest: Option<f64>,
    named: &'call CallFacts<'call>,
    redactor: &'call Redactor,
}

impl Reader<'_> {
    async fn receive(
        &self,
        pending: http::PendingStream,
        routed: bool,
    ) -> Result<(Vec<String>, Option<Box<NativeTextErrorPayload>>), CallFailure> {
        let (mapped, payload) = match timeout(self.deadline, pending).await {
            Ok(Ok(stream)) => return collect_stream(stream, self.named, self).await,
            Ok(Err(failure)) => refused(failure, self.named, self.redactor),
            Err(_elapsed) => {
                let expired = self.timed_out("Request timed out.".to_owned());
                let payload = NativeTextErrorPayload::from_class(&expired.0);
                (expired, Box::new(payload))
            }
        };
        if routed {
            return Err(mapped);
        }
        Ok((Vec::new(), Some(payload)))
    }

    pub(super) async fn read(
        &self,
        stream: &mut StreamState<TextCompletionError>,
        first: bool,
        opened: Instant,
    ) -> Result<Option<StreamChunk>, CallFailure> {
        let elapsed = opened.elapsed().as_secs_f64();
        if let Some(limit) = self.longest
            && elapsed > limit
        {
            let message = format!(
                "Stream exceeded max streaming duration of {limit:?}s (elapsed {elapsed:.1}s)"
            );
            return Err(self.timed_out(message));
        }
        let left = self.deadline.saturating_sub(self.started.elapsed());
        let Ok(item) = timeout(left, next_chunk(stream)).await else {
            return Err(self.timed_out("Request timed out.".to_owned()));
        };
        item.transpose()
            .map_err(|error| caught(&error, first, self.named, self.redactor))
    }

    fn timed_out(&self, message: String) -> CallFailure {
        let failure = CompletionFailure {
            status: 408,
            error_type: None,
            param: None,
            message,
        };
        provider_failure(&RawSource::Completion(&failure), self.named, self.redactor)
    }
}
