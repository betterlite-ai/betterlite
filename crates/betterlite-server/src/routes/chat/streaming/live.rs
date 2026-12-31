use std::mem;
use std::sync::PoisonError;

use betterlite_core::operation::chat::ChatStreamAnswer;
use betterlite_http::error::HttpError;
use betterlite_openai::stream::SseParser;
use betterlite_router_ports::completion_ports::stream_codec::Live;
use betterlite_sdk::router_completion::types::RouterError;
use futures_util::{StreamExt as _, stream};
use opentelemetry::Context;

// Keep the connection on this attempt until StreamTakeover consumes it. The SDK still processes the response headers.
pub(super) fn capture(mut answer: ChatStreamAnswer, limit: usize) -> ChatStreamAnswer {
    let context = Context::current();
    let Some(slot) = context.get::<Live>() else {
        return answer;
    };
    let mut body = mem::replace(&mut answer.body, stream::empty().boxed());
    let chunks = async_stream::try_stream! {
        let mut parser = SseParser::default();
        let mut total = 0_usize;
        loop {
            let read = body.next().await.transpose()
                .map_err(|error| RouterError::from(error.to_string()))?;
            let events = if let Some(bytes) = &read {
                total = total.saturating_add(bytes.len());
                if total > limit {
                    Err(RouterError::from(HttpError::TooLarge { limit }.to_string()))?;
                }
                parser.push(bytes).map_err(|error| RouterError::from(error.to_string()))?
            } else {
                parser.finish()
            };
            for event in events {
                let payload = event.trim_ascii();
                if payload == b"[DONE]" { return; }
                if !payload.is_empty() {
                    yield serde_json::from_slice(payload).map_err(RouterError::from)?;
                }
            }
            if read.is_none() { return; }
        }
    };
    *slot.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(chunks.boxed());
    answer
}

mod tests;
