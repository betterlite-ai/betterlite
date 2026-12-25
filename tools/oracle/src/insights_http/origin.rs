#![cfg(test)]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use http::header::CONTENT_TYPE;
use http::{HeaderMap, Method, Request, Response, StatusCode};
use http_body_util::{BodyExt as _, Full, Limited};
use hyper::body::Incoming;
use tokio::time::timeout;

pub(crate) const MESSAGES_PATH: &str = "/v1/messages";
pub(crate) const COUNT_PATH: &str = "/v1/messages/count_tokens";
pub(crate) const BODY_LIMIT: usize = 0x0010_0000;
pub(crate) const RECORD_LIMIT: usize = 256;
const RESPONSE_DEADLINE: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Endpoint {
    Messages,
    CountTokens,
}

#[derive(Clone)]
pub(crate) struct Reply {
    pub(crate) status: StatusCode,
    pub(crate) content_type: &'static str,
    pub(crate) body: Bytes,
}

pub(crate) struct Recorded {
    pub(crate) endpoint: Endpoint,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Bytes,
}

#[derive(Default)]
pub(crate) struct Exchanges {
    pub(crate) messages: VecDeque<Reply>,
    pub(crate) counts: VecDeque<Reply>,
    pub(crate) recorded: Vec<Recorded>,
}

pub(super) async fn answer_origin(
    request: Request<Incoming>,
    exchanges: Arc<Mutex<Exchanges>>,
) -> Result<Response<Full<Bytes>>, http::Error> {
    let (parts, incoming) = request.into_parts();
    let endpoint = match (parts.method == Method::POST, parts.uri.path()) {
        (true, MESSAGES_PATH) => Endpoint::Messages,
        (true, COUNT_PATH) => Endpoint::CountTokens,
        _ => return respond(Err(StatusCode::NOT_FOUND)),
    };
    let collected = timeout(
        RESPONSE_DEADLINE,
        Limited::new(incoming, BODY_LIMIT).collect(),
    )
    .await;
    let answer = match collected {
        Ok(Ok(body)) => record(
            &exchanges,
            Recorded {
                endpoint,
                headers: parts.headers,
                body: body.to_bytes(),
            },
        ),
        Ok(Err(_too_large)) => Err(StatusCode::PAYLOAD_TOO_LARGE),
        Err(_elapsed) => Err(StatusCode::REQUEST_TIMEOUT),
    };
    respond(answer)
}

fn record(exchanges: &Mutex<Exchanges>, recorded: Recorded) -> Result<Reply, StatusCode> {
    let mut state = exchanges
        .lock()
        .map_err(|_poisoned| StatusCode::INTERNAL_SERVER_ERROR)?;
    if state.recorded.len() >= RECORD_LIMIT {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let queue = match recorded.endpoint {
        Endpoint::Messages => &mut state.messages,
        Endpoint::CountTokens => &mut state.counts,
    };
    let scripted = queue.pop_front();
    state.recorded.push(recorded);
    // a request the test did not script gets a status no scripted reply uses
    scripted.ok_or(StatusCode::NOT_IMPLEMENTED)
}

fn respond(answer: Result<Reply, StatusCode>) -> Result<Response<Full<Bytes>>, http::Error> {
    match answer {
        Ok(reply) => Response::builder()
            .status(reply.status)
            .header(CONTENT_TYPE, reply.content_type)
            .body(Full::new(reply.body)),
        Err(status) => Response::builder()
            .status(status)
            .body(Full::new(Bytes::new())),
    }
}
