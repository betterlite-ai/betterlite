use std::collections::VecDeque;

use betterlite_core::api::response_chat_dispatch::error::BridgeStreamError;
use betterlite_core::api::response_chat_dispatch::port::BridgeStream;
use betterlite_openai::chat::deployment::vertex::{
    VertexChatFailure, VertexFrameFailure, VertexFrameStream, VertexRejection,
};
use futures_util::stream;

use crate::vertex_dispatch::error::warn_rejection;

// The partner operations already hand over ModelResponseStream values, so their frames pass through as sent
pub(crate) fn bridge(stream: BridgeStream) -> VertexFrameStream {
    Box::pin(stream::unfold(
        BridgeState {
            stream,
            pending: VecDeque::new(),
            done: false,
        },
        |mut state| async move { state.next_frame().await.map(|item| (item, state)) },
    ))
}

struct BridgeState {
    stream: BridgeStream,
    pending: VecDeque<Result<Vec<u8>, VertexFrameFailure>>,
    done: bool,
}

// a JSON bridge step keeps its source; the other bridge failures render as the seam's refusal
fn bridge_failure(error: BridgeStreamError) -> VertexChatFailure {
    match error {
        BridgeStreamError::Json(source) => VertexChatFailure::from(source),
        other @ (BridgeStreamError::Translate(_)
        | BridgeStreamError::Wrapper(_)
        | BridgeStreamError::View(_)
        | BridgeStreamError::Upstream { .. }) => {
            warn_rejection(&other);
            VertexChatFailure::Rejected {
                status: 500,
                kind: VertexRejection::Body,
                message: other.to_string(),
            }
        }
    }
}

impl BridgeState {
    async fn next_frame(&mut self) -> Option<Result<Vec<u8>, VertexFrameFailure>> {
        loop {
            if let Some(item) = self.pending.pop_front() {
                return Some(item);
            }
            if self.done {
                return None;
            }
            match self.stream.next().await {
                Ok(Some(value)) => match serde_json::to_string(&value) {
                    Ok(text) => self
                        .pending
                        .push_back(Ok(format!("data: {text}\n\n").into_bytes())),
                    Err(error) => {
                        self.done = true;
                        return Some(Err(VertexFrameFailure::from(error)));
                    }
                },
                Ok(None) => {
                    self.done = true;
                    return None;
                }
                Err(error) => {
                    self.done = true;
                    return Some(Err(bridge_failure(error)));
                }
            }
        }
    }
}
