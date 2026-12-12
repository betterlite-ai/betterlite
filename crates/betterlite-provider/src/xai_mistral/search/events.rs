use super::{Answer, Object, OnceLock, OperationError, Upstream, unavailable};
use async_trait::async_trait;
use betterlite_core::api::{
    messages_stream_split::errors::StreamFailure,
    response_chat_dispatch::port::{BridgeStream, ResponsesEventStream},
};
use betterlite_http::proxy::{StreamResponse, stream::Lease};
use betterlite_openai::stream::SseParser;
use futures_util::stream;
use http::{HeaderMap, StatusCode, header::CONTENT_LENGTH};
use reqwest::{Body, Response};
use std::{collections::VecDeque, io};

pub(super) type Connection = (StatusCode, HeaderMap, Lease);

struct Events {
    response: Response,
    parser: SseParser,
    pending: VecDeque<Vec<u8>>,
    hidden: Object,
}

pub(super) fn receive(
    stream: StreamResponse,
    connection: &OnceLock<Connection>,
) -> Result<Answer, OperationError> {
    let StreamResponse { response, lease } = stream;
    let mut headers = response.headers().clone();
    headers.remove(CONTENT_LENGTH);
    connection
        .set((response.status(), headers, lease))
        .map_err(|_| unavailable())?;
    Ok(Answer::Events(Box::new(Events {
        response,
        parser: SseParser::default(),
        pending: VecDeque::new(),
        hidden: Object::new(),
    })))
}

#[async_trait]
impl ResponsesEventStream for Events {
    async fn next_event(&mut self) -> Option<Result<Vec<u8>, StreamFailure>> {
        loop {
            if let Some(frame) = self.pending.pop_front() {
                return (frame != b"[DONE]").then_some(Ok(frame));
            }
            match self.response.chunk().await {
                Err(error) => {
                    return Some(Err(StreamFailure::Unclassified {
                        text: error.to_string(),
                    }));
                }
                Ok(Some(chunk)) => match self.parser.push(&chunk) {
                    Ok(frames) => self.pending.extend(frames),
                    Err(error) => {
                        return Some(Err(StreamFailure::Unclassified {
                            text: error.to_string(),
                        }));
                    }
                },
                Ok(None) => {
                    self.pending.extend(self.parser.finish());
                    if self.pending.is_empty() {
                        return None;
                    }
                }
            }
        }
    }

    fn hidden_params(&self) -> &Object {
        &self.hidden
    }
}

pub(super) fn deliver(
    stream: BridgeStream,
    connection: OnceLock<Connection>,
) -> Result<Upstream, OperationError> {
    let (status, headers, lease) = connection.into_inner().ok_or_else(unavailable)?;
    let frames = stream::try_unfold(Some(stream), |state| async move {
        let Some(mut events) = state else {
            return Ok::<_, io::Error>(None);
        };
        let Some(chunk) = events.next().await.map_err(io::Error::other)? else {
            return Ok(Some((b"data: [DONE]\n\n".to_vec(), None)));
        };
        let text = serde_json::to_string(&chunk)?;
        Ok(Some((
            format!("data: {text}\n\n").into_bytes(),
            Some(events),
        )))
    });
    let mut outgoing = http::Response::new(Body::wrap_stream(frames));
    *outgoing.status_mut() = status;
    *outgoing.headers_mut() = headers;
    Ok(Upstream::Streaming(StreamResponse {
        response: Response::from(outgoing),
        lease,
    }))
}
