use super::{Object, Upstream};
use async_trait::async_trait;
use betterlite_core::api::{
    messages_stream_split::errors::StreamFailure,
    response_chat_dispatch::port::{BridgeStream, ResponsesEventStream},
};
use betterlite_http::proxy::{StreamResponse, stream::Lease};
use betterlite_openai::stream::SseParser;
use futures_util::stream;
use http::header::CONTENT_LENGTH;
use reqwest::{Body, Response};
use std::{collections::VecDeque, io};

pub(super) struct Connection {
    head: http::Response<()>,
    lease: Lease,
}

struct Events {
    response: Response,
    parser: SseParser,
    pending: VecDeque<Vec<u8>>,
    hidden: Object,
}

pub(super) fn receive(stream: StreamResponse) -> (Box<dyn ResponsesEventStream>, Connection) {
    let StreamResponse { response, lease } = stream;
    let mut head = http::Response::new(());
    *head.status_mut() = response.status();
    head.headers_mut().clone_from(response.headers());
    head.headers_mut().remove(CONTENT_LENGTH);
    let connection = Connection { head, lease };
    let events = Events {
        response,
        parser: SseParser::default(),
        pending: VecDeque::new(),
        hidden: Object::new(),
    };
    (Box::new(events), connection)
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

impl Connection {
    pub(super) fn deliver(self, stream: BridgeStream) -> Upstream {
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
        let outgoing = self.head.map(|()| Body::wrap_stream(frames));
        Upstream::Streaming(StreamResponse {
            response: Response::from(outgoing),
            lease: self.lease,
        })
    }
}

use betterlite_core::api::chat_response_stream::source::AsyncChunkStream;
use betterlite_models::decisions::Json;
use betterlite_openai::{mistral_chat::stream::chunk_parser, xai_chat::stream::parse_chunk};
use chrono::Utc;
use uuid::Uuid;

struct ChatEvents {
    events: Box<dyn ResponsesEventStream>,
    xai: bool,
}

#[async_trait]
impl AsyncChunkStream for ChatEvents {
    async fn next_chunk(&mut self) -> Result<Option<Json>, StreamFailure> {
        let Some(frame) = self.events.next_event().await.transpose()? else {
            return Ok(None);
        };
        let failure = |text| StreamFailure::Unclassified { text };
        let mut raw = serde_json::from_slice(&frame).map_err(|error| failure(error.to_string()))?;
        let now = || Utc::now().timestamp();
        let reply = if self.xai {
            parse_chunk(&mut raw, Uuid::new_v4, now).map_err(|error| failure(error.to_string()))?
        } else {
            chunk_parser(&mut raw, Uuid::new_v4, now).map_err(|error| failure(error.to_string()))?
        };
        super::convert(reply)
            .map(Some)
            .map_err(|error| failure(error.to_string()))
    }
}

pub(in crate::xai_mistral) fn native(stream: StreamResponse, xai: bool) -> Upstream {
    let (events, connection) = receive(stream);
    let wire = ChatEvents { events, xai };
    connection.deliver(BridgeStream::Wire(Box::new(wire)))
}
mod tests;
