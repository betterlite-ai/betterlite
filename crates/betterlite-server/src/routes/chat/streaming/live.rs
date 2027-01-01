use std::sync::PoisonError;
use std::{io, mem};

use betterlite_core::operation::chat::ChatStreamAnswer;
use betterlite_error::dispatch::{DispatchInput, RawException, dispatch};
use betterlite_error::error::TaxonomyError;
use betterlite_http::error::{HttpError, StreamReadError};
use betterlite_models::decisions::Json;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::stream::{
    SseError, SseParser,
    event::{StreamEvent, parse_event},
};
use betterlite_redact::secret::Redactor;
use betterlite_router_ports::completion_ports::stream_codec::{ChunkError, Live, parse_error};
use betterlite_sdk::router_completion::types::RouterError;
use futures_util::{StreamExt as _, stream};
use opentelemetry::Context;

// Keep the connection on this attempt until StreamTakeover consumes it. The SDK still processes the response headers.
pub(super) fn capture(mut answer: ChatStreamAnswer, executor: &ChatExecutor) -> ChatStreamAnswer {
    let context = Context::current();
    let Some(slot) = context.get::<Live>() else {
        return answer;
    };
    let mut body = mem::replace(&mut answer.body, stream::empty().boxed());
    let limit = executor.client.limits.body_bytes;
    let redactor = executor.redactor.clone();
    let chunks = async_stream::try_stream! {
        let mut parser = SseParser::default();
        let mut total = 0_usize;
        loop {
            let read = body.next().await.transpose()
                .map_err(|error| body_failure(error, &redactor))?;
            let events = if let Some(bytes) = &read {
                total = total.saturating_add(bytes.len());
                if total > limit {
                    Err(read_failure(SseError::Body(HttpError::TooLarge { limit })))?;
                }
                parser.push(bytes).map_err(read_failure)?
            } else {
                parser.finish()
            };
            for event in events {
                let payload = event.trim_ascii();
                if payload == b"[DONE]" { return; }
                if !payload.is_empty() {
                    yield decode(payload, &redactor)?;
                }
            }
            if read.is_none() { return; }
        }
    };
    *slot.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(chunks.boxed());
    answer
}

fn read_failure(error: SseError) -> RouterError {
    let timeout = matches!(
        error,
        SseError::Timeout(_) | SseError::Body(HttpError::Timeout)
    ) || matches!(&error, SseError::Body(HttpError::Request(source)) if source.is_timeout());
    classified(timeout, io::Error::other(error))
}

fn body_failure(error: StreamReadError, redactor: &Redactor) -> ChunkError {
    match error {
        StreamReadError::Provider(failure) => raised(failure.status, &failure.message, redactor),
        StreamReadError::Transport(source) => {
            ChunkError::from(read_failure(SseError::Body(source)))
        }
        StreamReadError::Timeout(elapsed) => {
            ChunkError::from(read_failure(SseError::Timeout(elapsed)))
        }
        other @ (StreamReadError::Connection(_)
        | StreamReadError::Encode(_)
        | StreamReadError::Local(_)
        | StreamReadError::Unsupported(_)) => {
            ChunkError::from(classified(false, io::Error::other(other)))
        }
    }
}

fn classified(timeout: bool, cause: io::Error) -> RouterError {
    let provider = "chat".to_owned();
    let failure = if timeout {
        TaxonomyError::Timeout {
            provider,
            model: None,
            cause,
        }
    } else {
        TaxonomyError::Transport {
            provider,
            model: None,
            cause,
        }
    };
    RouterError::from(failure.classify())
}

fn decode(payload: &[u8], redactor: &Redactor) -> Result<Json, ChunkError> {
    let mut raw = serde_json::from_slice(payload).map_err(parse_error)?;
    if let Json::Object(fields) = &mut raw {
        fields.shift_remove("_hidden_params");
        if let Some(error) = fields.shift_remove("error")
            && error != Json::Null
            && let Ok(Some(StreamEvent::Error(event))) = parse_event(payload, "", true)
        {
            return Err(raised(Some(event.status_code), &event.message, redactor));
        }
    }
    Ok(raw)
}

// CustomStreamWrapper raises OpenAIError(status_code, message) into exception_type, timeout phrases first
fn raised(status: Option<u16>, message: &str, redactor: &Redactor) -> ChunkError {
    let message = redactor.redact_internal_details(message);
    let input = DispatchInput::Raw(Box::new(RawException {
        model: String::new(),
        custom_llm_provider: "openai".to_owned(),
        error_str: message.clone(),
        status_code: status,
        status_code_is_synthesized: false,
        message: Some(message),
        body: None,
        exception_type: "OpenAIError".to_owned(),
    }));
    ChunkError {
        error: Box::new(RouterError::from(dispatch(&input, redactor))),
        original_status: status,
    }
}

mod tests;
