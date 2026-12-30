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
use betterlite_streaming::stream_chunk_shaping::records::StreamChunk;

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
            let failure = CompletionFailure {
                status: details.status.unwrap_or(500),
                error_type: details.error_type,
                param: details.param,
                message: details.message,
            };
            return provider_failure(&RawSource::Completion(&failure), named, redactor);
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
    let mapped = provider_failure(&RawSource::Stream(error), &inner, redactor);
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

// The provider's stream, read until it ends or fails: a trailing usage-only chunk moves its usage onto the last chunk LiteLLM can convert.
pub(super) async fn collect_stream(
    mut stream: StreamState<TextCompletionError>,
    (facts, named): (&CallFacts<'_>, &CallFacts<'_>),
    redactor: &Redactor,
) -> Result<(Vec<String>, Option<CallFailure>), CallFailure> {
    let mut kept: Vec<StreamChunk> = Vec::new();
    let mut budget = StreamBudget::default();
    let mut failed = None;
    while let Some(item) = next_chunk(&mut stream).await {
        let chunk = match item {
            Ok(chunk) => chunk,
            Err(error) => {
                failed = Some(caught(&error, kept.is_empty(), named, redactor));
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
