use std::time::Duration;

use betterlite_http::error::StreamReadError;
use betterlite_models::decisions::Json;
use betterlite_openai::codestral_call::error::CodestralCallError;
use betterlite_openai::text_completion_stream::TextStreamDecodeError;
use futures_util::stream::BoxStream;
use http::HeaderMap;
use thiserror::Error;

use crate::api::response_id_traversal::response_id::ResponseRewriteError;
use crate::message_utilities::response_streams::StreamError;

// A failed read has no chunk to convert. Keep its cause separate from malformed chunks.
#[derive(Debug, Error)]
pub enum TextStreamFailure {
    #[error("the text stream read failed")]
    Read(#[from] StreamReadError),
    #[error(transparent)]
    Chunk(#[from] StreamError),
    #[error("the text stream event is invalid")]
    Decode(#[from] TextStreamDecodeError),
    #[error("the text stream JSON conversion failed")]
    Json(#[from] serde_json::Error),
    #[error("the Codestral stream failed")]
    Codestral(#[source] Box<CodestralCallError>),
    #[error("the text response conversion failed")]
    Rewrite(#[from] ResponseRewriteError),
}

pub struct TextStreamAnswer {
    pub body: BoxStream<'static, Result<Json, TextStreamFailure>>,
    pub upstream_headers: HeaderMap,
    pub upstream_time: Duration,
}

// The text chunks the route frames as SSE, already run through B5366's text completion wrapper.
pub struct TextStreamResult {
    pub body: BoxStream<'static, Result<Json, TextStreamFailure>>,
    pub upstream_headers: HeaderMap,
    pub upstream_time: Duration,
}
