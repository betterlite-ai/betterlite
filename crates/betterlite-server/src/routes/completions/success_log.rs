use std::sync::{Arc, PoisonError};
use std::time::SystemTime;

use betterlite_core::operation::text_completion::ChatCallAnswer;
use betterlite_core::operation::text_stream::TextStreamAnswer;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use futures_util::StreamExt as _;

use crate::app::inference::chat_stream::end_of_stream::StreamEnd;
use crate::app::inference::chat_stream::logging::{ChatRequestLogging, LoggedRequest};
use crate::app::inference::chat_stream::snapshot::ChunkLog;
use crate::routes::chat::call_hooks::RouteCall;

// the inner CustomStreamWrapper keeps each chat chunk it yields, before the text wrapper turns it into text
pub(super) fn recorded(answer: TextStreamAnswer, log: Option<&ChunkLog>) -> TextStreamAnswer {
    let Some(kept) = log.cloned() else {
        return answer;
    };
    let body = answer
        .body
        .inspect(move |item| {
            if let Ok(Json::Object(chunk)) = item {
                kept.stream
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .chunks
                    .push(chunk.clone());
            }
        })
        .boxed();
    TextStreamAnswer {
        body,
        upstream_headers: answer.upstream_headers,
        upstream_time: answer.upstream_time,
    }
}

// a bridged chat stream keeps its chunks too; a buffered answer logs through the full reply exit instead
pub(super) fn recorded_chat(answer: ChatCallAnswer, log: Option<&ChunkLog>) -> ChatCallAnswer {
    match answer {
        ChatCallAnswer::Streamed(stream) => ChatCallAnswer::Streamed(recorded(stream, log)),
        ChatCallAnswer::Buffered(result) => ChatCallAnswer::Buffered(result),
    }
}

// the inner wrapper's end of stream on the request's own state; the proxy arms no text wrapper, so nothing parks it
pub(super) fn stream_end(call: &RouteCall<'_>, log: Option<ChunkLog>) -> Option<StreamEnd> {
    let (Some(step), Some(exit), Some(kept)) = (&call.stepped, &call.exit, log) else {
        return None;
    };
    let logged = LoggedRequest {
        state: Arc::clone(&step.logging),
        parking: None,
        success: Arc::clone(&exit.handler),
    };
    let logging = ChatRequestLogging {
        logged: Some(logged),
        tracker: exit.tracker.clone(),
        now: SystemTime::now,
    };
    Some(StreamEnd {
        logging: Arc::new(logging),
        log: kept,
        // the logging ports read the request's state, never the request data
        request_data: JsonObject::new(),
        tracker: exit.tracker.clone(),
        cache: None,
    })
}
