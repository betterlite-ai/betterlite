use super::{StreamBudget, internal_failure};
use crate::moderation::error::{CallFacts, CallFailure, RawSource, provider_failure};
use betterlite_error::error::class_message;
use betterlite_openai::text_completion_execution::failure::CompletionFailure;
use betterlite_openai::text_completion_stream::shaped_chunk;
use betterlite_openai::text_completion_transport::error::{
    ErrorSource, ErrorStatus, TextCompletionError, TextCompletionFailure,
};
use betterlite_openai::text_completion_transport::sdk::SdkError;
use betterlite_openai::text_completion_transport::stream::{
    StreamState, TEXT_COMPLETION_PROVIDER, next_chunk,
};
use betterlite_redact::secret::Redactor;
use betterlite_router::chat_stream_fallback::ports::mid_stream_failure;
use betterlite_streaming::provider_chunk_decode::error::ProviderChunkError::Shape;
use betterlite_streaming::stream_chunk_shaping::StreamShapeError;
use betterlite_streaming::stream_chunk_shaping::records::StreamChunk;
use std::time::{Duration, Instant};
use tokio::time::timeout;

// handler.py wraps a failed create() in OpenAIError with status 500 unless it has one; a raw status error keeps the body the SDK parsed
pub(super) fn refused(
    failure: TextCompletionFailure,
    named: &CallFacts<'_>,
    redactor: &Redactor,
) -> CallFailure {
    let error = match failure {
        TextCompletionFailure::Wrapped(mut error) => {
            if error.status == ErrorStatus::Missing {
                error.status = ErrorStatus::Code(500);
            }
            error
        }
        TextCompletionFailure::Raw(SdkError::Status(details)) => {
            let completion = CompletionFailure {
                status: details.status.unwrap_or(500),
                error_type: details.error_type,
                param: details.param,
                message: details.message,
            };
            return provider_failure(&RawSource::Completion(&completion), named, redactor);
        }
        TextCompletionFailure::Raw(source) => TextCompletionError {
            status: ErrorStatus::Missing,
            message: source.to_string(),
            headers: None,
            source: Box::new(ErrorSource::Sdk(Box::new(source))),
        },
    };
    provider_failure(&RawSource::Stream(&error), named, redactor)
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

// The call's deadline bounds the whole collection, reads that bring only comments included, so the chunks before it survive.
pub(super) struct Reader<'call> {
    pub(super) started: Instant,
    pub(super) deadline: Duration,
    pub(super) longest: Option<f64>,
    pub(super) named: &'call CallFacts<'call>,
    pub(super) redactor: &'call Redactor,
}

impl Reader<'_> {
    async fn read(
        &self,
        stream: &mut StreamState<TextCompletionError>,
        first: bool,
    ) -> Result<Option<StreamChunk>, CallFailure> {
        let elapsed = self.started.elapsed().as_secs_f64();
        // streaming_handler.py checks LITELLM_MAX_STREAMING_DURATION_SECONDS before each read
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

// The provider's stream, read until it ends or fails: a trailing usage-only chunk moves its usage onto the last chunk LiteLLM can convert.
pub(super) async fn collect_stream(
    mut stream: StreamState<TextCompletionError>,
    facts: &CallFacts<'_>,
    reader: &Reader<'_>,
) -> Result<(Vec<String>, Option<CallFailure>), CallFailure> {
    let mut kept: Vec<StreamChunk> = Vec::new();
    let mut budget = StreamBudget::default();
    let mut failed = None;
    loop {
        let chunk = match reader.read(&mut stream, kept.is_empty()).await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(failure) => {
                failed = Some(failure);
                break;
            }
        };
        let bytes =
            serde_json::to_vec(&chunk).map_err(|source| internal_failure(&source, facts))?;
        budget
            .charge(bytes.len())
            .map_err(|limit| internal_failure(&limit, facts))?;
        if !chunk.choices.is_empty() {
            kept.push(chunk);
            continue;
        }
        let Some(usage) = chunk.usage else {
            continue;
        };
        if let Some(last) = kept.last_mut() {
            last.usage = Some(usage);
        }
    }
    let mut chunks = Vec::with_capacity(kept.len());
    for chunk in kept {
        let shaped = shaped_chunk(chunk, "").map_err(|source| internal_failure(&source, facts))?;
        let text =
            serde_json::to_string(&shaped).map_err(|source| internal_failure(&source, facts))?;
        chunks.push(text);
    }
    Ok((chunks, failed))
}
