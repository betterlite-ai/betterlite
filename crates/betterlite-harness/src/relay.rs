pub mod gateway;
pub mod sdk;
mod sdk_stream;
mod tests;

use std::sync::Arc;

use betterlite_http::error::HttpError;
use bytes::Bytes;
use futures_util::stream::BoxStream;
use http::HeaderMap;
use rust_decimal::Decimal;
use serde::Serialize;

use crate::endpoint::ModelEndpoint;
use crate::endpoint::errors::{ErrorBody, Failure};
use crate::endpoint::sse::SSEUsageParser;
use crate::endpoint::usage::usage_from_body;
use crate::types::JsonObject;

pub const SSE_MEDIA_TYPE: &str = "text/event-stream";

pub type ReplyStream = BoxStream<'static, Result<Bytes, HttpError>>;

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum ReplyBody {
    Error(ErrorBody),
    Answer(JsonObject),
}

pub enum RelayReply {
    Json {
        status: u16,
        body: ReplyBody,
    },
    Stream {
        status: u16,
        headers: HeaderMap,
        media_type: Option<&'static str>,
        body: ReplyStream,
    },
}

#[must_use]
pub fn cost_model(endpoint_model: Option<&str>, body: &JsonObject) -> Option<String> {
    if let Some(model) = endpoint_model {
        return Some(model.to_owned());
    }
    body.get("model")
        .and_then(|value| value.as_str())
        .map(str::to_owned)
}

pub(crate) enum RecordGate {
    Below(u16),
    Always,
}

pub(crate) struct StreamRecorder {
    pub(crate) endpoint: Arc<ModelEndpoint>,
    pub(crate) model: Option<String>,
    pub(crate) parser: SSEUsageParser,
    pub(crate) collected: Vec<u8>,
    pub(crate) is_sse: bool,
    pub(crate) cost: Option<Decimal>,
    pub(crate) gate: RecordGate,
}

impl StreamRecorder {
    pub(crate) fn observe(&mut self, chunk: &[u8]) {
        if self.is_sse {
            self.parser.feed(chunk);
        } else {
            self.collected.extend_from_slice(chunk);
        }
    }
}

impl Drop for StreamRecorder {
    fn drop(&mut self) {
        let record = match self.gate {
            RecordGate::Below(status) => status < 400,
            RecordGate::Always => true,
        };
        if !record {
            return;
        }
        self.parser.close();
        let (input, output) = if self.is_sse {
            (self.parser.input_tokens, self.parser.output_tokens)
        } else {
            usage_from_body(&self.collected)
        };
        self.endpoint
            .record(self.model.as_deref(), input, output, self.cost);
    }
}

pub(crate) fn error_reply(
    endpoint: &ModelEndpoint,
    failure: &Failure,
    status: Option<u16>,
) -> RelayReply {
    let reply = endpoint.error(failure, status);
    RelayReply::Json {
        status: reply.status,
        body: ReplyBody::Error(reply.body),
    }
}
