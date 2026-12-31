use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Bytes;
use betterlite_core::operation::text_stream::TextStreamFailure;
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json;
use betterlite_openai::text_completion_stream::{DONE_FRAME, without_nulls};
use betterlite_redact::secret::Redactor;
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;

use crate::app::inference::chat_stream::end_of_stream::finish_stream;
use crate::routes::completions::success_log::StreamExits;
use crate::server::error::STREAM_FAILURE_MESSAGE;

use super::pump::FrameSource;

// the text wrapper's chunks as the route's SSE frames
pub(super) struct ChunkFrames {
    pub(super) body: BoxStream<'static, Result<Json, TextStreamFailure>>,
    // a stepped call's end of stream, logged once the body drains without an error
    pub(super) end: Option<Arc<StreamExits>>,
}

#[async_trait]
impl FrameSource<io::Error> for ChunkFrames {
    type Item = Bytes;

    // A drained body still yields the [DONE] end marker the route's pump expects.
    async fn fill(&mut self, pending: &mut VecDeque<Bytes>) -> Result<bool, io::Error> {
        let Some(item) = self.body.next().await else {
            if let Some(exits) = &self.end {
                finish_stream(&exits.end).await;
            }
            pending.push_back(Bytes::from_static(DONE_FRAME.as_bytes()));
            return Ok(true);
        };
        let chunk = item.map_err(io::Error::other)?;
        let value = serde_json::to_value(&chunk).map_err(io::Error::other)?;
        let failed = matches!(&chunk, Json::Object(fields) if fields.contains_key("error"));
        let payload = if failed { value } else { without_nulls(value) };
        let text = serde_json::to_string(&payload).map_err(io::Error::other)?;
        pending.push_back(Bytes::from(format!("data: {text}\n\n")));
        // a provider error event ends LiteLLM's stream on its own, without a [DONE]
        Ok(failed)
    }
}

// Only the terminal SSE frame uses the provider message to apply ProxyException's routing codes.
pub(crate) fn write_error(
    status: u16,
    (error_type, param): (WireField, WireField),
    routing_message: Option<&str>,
    redactor: &Redactor,
) -> ErrorResponse {
    let (kind, parameter, code) = if let Some(text) = routing_message {
        let init = ProxyExceptionInit {
            message: text.to_owned(),
            error_type: String::new(),
            param: None,
            code: ExceptionCode::Status(i64::from(status)),
            headers: BTreeMap::new(),
            openai_code: None,
            provider_specific_fields: BTreeMap::new(),
        };
        (
            redacted(error_type, redactor),
            redacted(param, redactor),
            ProxyException::new(init).code,
        )
    } else {
        (error_type, param, status.to_string())
    };
    let error = ErrorObject {
        message: String::from(STREAM_FAILURE_MESSAGE),
        error_type: kind,
        param: parameter,
        code: WireField::Text(code),
    };
    ErrorResponse { error }
}

// A provider's own type or param can carry a credential, so it is redacted like a message.
fn redacted(field: WireField, redactor: &Redactor) -> WireField {
    match field {
        WireField::Text(text) => WireField::Text(redactor.redact_string(&text)),
        kept @ (WireField::Missing(_) | WireField::Null) => kept,
    }
}
