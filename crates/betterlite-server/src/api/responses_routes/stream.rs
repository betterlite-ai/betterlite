use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::SystemTime;

use axum::http::HeaderMap;
use betterlite_core::api::responses_create_http::service::CreateLive;
use betterlite_core::api::responses_stream_driver::source::SourceFailure;
use betterlite_core::api::responses_stream_errors::ResponsesStreamErrorState;
use betterlite_core::api::responses_stream_errors::failure::{
    FailureCause, FailureKind as CauseKind,
};
use betterlite_models::decisions::Json;
use betterlite_openai::response_events::event_decode::decode_response_event;
use futures_util::StreamExt as _;
use uuid::Uuid;

use crate::data_generator_select::{AsyncDataGenerator as _, GeneratorInput};
use crate::first_byte_sse::ProducedResponse;
use crate::messages_first_chunk::answer::first_chunk_answer;
use crate::shared_stream::call::StreamAbort;
use crate::shared_stream::sse::Emitted;
use crate::sse_data_generator::types::{
    CleanupOutcome, ErrorStateSource, FailureKind, FailureParam, FailureType, SseDataGenerator,
    StreamCleanup, StreamErrorState, StreamFailure, StreamSource,
};
use crate::stream_chunks::{ChunkKind, StreamChunk, StreamItem};

pub(crate) struct StreamState;

impl ErrorStateSource for StreamState {
    fn new_state(&self) -> Box<dyn StreamErrorState + Send> {
        Box::new(FailureState(ResponsesStreamErrorState::new(
            Arc::new(SystemTime::now),
            Arc::new(Uuid::new_v4),
            None,
        )))
    }
}

impl StreamCleanup<()> for StreamState {
    fn finalize(&self, _outcome: CleanupOutcome<()>) {}
}

struct FailureState(ResponsesStreamErrorState);

impl StreamErrorState for FailureState {
    fn observe_chunk(&mut self, item: &StreamItem) {
        if let StreamItem::Chunk(chunk) = item
            && let Err(error) = self.0.observe_chunk(&Json::Object(chunk.body.clone()))
        {
            tracing::warn!(%error, "invalid Responses stream identity");
        }
    }
    fn mark_emitted(&mut self, frame: String) -> String {
        self.0.mark_emitted(frame)
    }
    fn format_failure(&mut self, failure: &StreamFailure) -> Option<String> {
        self.0.format_failure(&FailureCause {
            kind: CauseKind::Plain,
            text: failure.message.clone(),
            message: None,
            error_type: None,
            code: None,
            status_code: failure
                .status_code
                .map(|status| Json::Number(serde_json::Number::from(status))),
            body: failure.body.as_deref().cloned(),
            original_exception: None,
        })
    }
}

pub(super) async fn answer(live: CreateLive, generator: &SseDataGenerator<()>) -> ProducedResponse {
    let source = live.source;
    let items = async_stream::stream! {
        let mut source = source;
        let mut terminal = false;
        while let Some(payload) = source.next_payload().await {
            let bytes = match payload {
                Ok(bytes) => bytes,
                Err(error) => { yield Err(failure(match error { SourceFailure::Decode(text) => text, SourceFailure::Transport(transport) => transport.message })); return; }
            };
            if bytes == b"[DONE]" { break; }
            if let Err(error) = decode_response_event(&bytes) { yield Err(failure(error.to_string())); return; }
            match serde_json::from_slice::<Json>(&bytes) {
                Ok(Json::Object(body)) => {
                    terminal |= matches!(body.get("type"), Some(Json::Text(kind)) if matches!(kind.as_str(), "response.completed" | "response.failed" | "response.incomplete"));
                    yield Ok(StreamItem::Chunk(StreamChunk { body, kind: ChunkKind::Event, hidden: IndexMap::new() }));
                }
                Ok(_) => { yield Err(failure(String::from("expected a Responses event"))); return; }
                Err(error) => { yield Err(failure(error.to_string())); return; }
            }
        }
        if !terminal { yield Err(failure(String::from("Responses stream ended before a terminal event"))); }
    }.boxed();
    let emitted = generator
        .generate(GeneratorInput {
            response: StreamSource {
                items,
                hidden: IndexMap::new(),
                snapshot: None,
            },
            key: (),
            request_data: BTreeMap::new(),
            request: None,
            responses_stream_errors: true,
        })
        .map(|item| {
            item.map(Emitted::Frame).map_err(|error| StreamAbort {
                status: 500,
                detail: error.to_string(),
            })
        })
        .boxed();
    first_chunk_answer(emitted, HeaderMap::new(), None, false).await
}

use indexmap::IndexMap;

fn failure(message: String) -> StreamFailure {
    StreamFailure {
        message,
        error_type: FailureType::Missing,
        param: FailureParam::Null,
        status_code: Some(500),
        code: None,
        body: None,
        kind: FailureKind::Other,
    }
}
