use std::collections::VecDeque;

use betterlite_core::api::response_chat_dispatch::port::BridgeStream;
use betterlite_http::error::HttpError;
use betterlite_openai::chat::deployment::vertex::VertexFrameStream;
use futures_util::stream;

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
    pending: VecDeque<Result<Vec<u8>, HttpError>>,
    done: bool,
}

impl BridgeState {
    async fn next_frame(&mut self) -> Option<Result<Vec<u8>, HttpError>> {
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
                        tracing::warn!(message = %error, "the vertex partner chunk could not be written");
                        self.done = true;
                        return Some(Err(HttpError::Timeout));
                    }
                },
                Ok(None) => {
                    self.done = true;
                    return None;
                }
                Err(error) => {
                    tracing::warn!(message = %error, "the vertex partner stream failed");
                    self.done = true;
                    return Some(Err(HttpError::Timeout));
                }
            }
        }
    }
}
