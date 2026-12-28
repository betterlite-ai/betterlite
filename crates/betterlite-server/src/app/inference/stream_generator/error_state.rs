use std::sync::Arc;
use std::time::SystemTime;

use betterlite_core::api::responses_stream_errors::ResponsesStreamErrorState;
use betterlite_core::api::responses_stream_errors::failure::{
    FailureCause, FailureKind as CauseKind,
};
use betterlite_error::facts::ErrorCode;
use betterlite_models::decisions::Json;
use uuid::Uuid;

use crate::sse_data_generator::types::{
    ErrorStateSource, FailureType, StreamErrorState, StreamFailure,
};
use crate::stream_chunks::StreamItem;

// ResponsesStreamErrorState with the system clock and random response ids
pub(super) struct ResponsesErrors;

impl ErrorStateSource for ResponsesErrors {
    fn new_state(&self) -> Box<dyn StreamErrorState + Send> {
        Box::new(TypedFailures(ResponsesStreamErrorState::new(
            Arc::new(SystemTime::now),
            Arc::new(Uuid::new_v4),
            None,
        )))
    }
}

struct TypedFailures(ResponsesStreamErrorState);

impl StreamErrorState for TypedFailures {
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

    // format_failure reads the exception's type and code before its status, as _response_error_code does
    fn format_failure(&mut self, failure: &StreamFailure) -> Option<String> {
        let error_type = match &failure.error_type {
            FailureType::Text(text) => Some(Json::Text(text.clone())),
            FailureType::Missing | FailureType::Null => None,
        };
        let code = failure.code.as_deref().map(|code| match code {
            ErrorCode::Number(number) => Json::Number(serde_json::Number::from(*number)),
            ErrorCode::Text(text) => Json::Text(text.clone()),
        });
        let status_code = failure
            .status_code
            .map(|status| Json::Number(serde_json::Number::from(status)));
        self.0.format_failure(&FailureCause {
            kind: CauseKind::Plain,
            text: failure.message.clone(),
            message: None,
            error_type,
            code,
            status_code,
            body: failure.body.as_deref().cloned(),
            original_exception: None,
        })
    }
}
