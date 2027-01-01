use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::api::interactions::create::error::operation::{ClassScope, OperationFailure};
use betterlite_core::api::responses_handler::operation::AsyncResponsesOperation;
use betterlite_core::api::responses_handler::streams::{
    AsyncResponsesAnswer, AsyncResponsesEventStream, ResponsesAnswer,
};
use betterlite_core::api::responses_stream_driver::source::PayloadSource;
use betterlite_core::api::responses_transform::request::ResponsesRequest;
use betterlite_error::error::ErrorClass;
use betterlite_openai::api::responses_event_records::records::ResponsesAPIStreamingResponse as Event;
use betterlite_sdk::call_wrapper::error::plain_error;

use crate::api::responses_routes::provider::bridge::{Bridged, BridgedError, run};
use crate::app::inference::sdk_hooks::messages::status_class;
use crate::server::chat_setup::entry::RowInputs;
use crate::state::ServerState;

const DONE: &[u8] = b"[DONE]";

// litellm.aresponses for an interaction create on a provider with no interactions config, answered by the /v1/responses route's own create
pub(crate) struct ResponsesBridge {
    state: Arc<ServerState>,
    rows: Arc<RowInputs>,
}

impl ResponsesBridge {
    pub(super) fn new(state: &Arc<ServerState>, rows: &Arc<RowInputs>) -> Self {
        Self {
            state: Arc::clone(state),
            rows: Arc::clone(rows),
        }
    }
}

// the typed events of a live provider stream, one per payload
struct LiveEvents(Box<dyn PayloadSource>);

#[async_trait]
impl AsyncResponsesEventStream for LiveEvents {
    type Error = BridgedError;

    async fn next_event(&mut self) -> Option<Result<Event, BridgedError>> {
        let payload = self.0.next_payload().await?;
        let bytes = match payload {
            Ok(bytes) => bytes,
            Err(error) => return Some(Err(BridgedError::Stream(format!("{error:?}")))),
        };
        if bytes.as_slice() == DONE {
            return None;
        }
        Some(
            serde_json::from_slice(&bytes).map_err(|error| BridgedError::Stream(error.to_string())),
        )
    }
}

#[async_trait]
impl AsyncResponsesOperation for ResponsesBridge {
    type Context = ();
    type Error = BridgedError;

    async fn aresponses(
        &self,
        request: &ResponsesRequest,
        (): (),
    ) -> Result<AsyncResponsesAnswer<BridgedError>, BridgedError> {
        match run(&self.state, &self.rows, request).await? {
            Bridged::Response(response) => Ok(ResponsesAnswer::Complete(response)),
            Bridged::Live(source) => {
                let events: Box<dyn AsyncResponsesEventStream<Error = BridgedError>> =
                    Box::new(LiveEvents(source));
                Ok(ResponsesAnswer::Stream(events))
            }
        }
    }
}

impl OperationFailure for BridgedError {
    fn operation_class(&self, scope: &ClassScope<'_>) -> ErrorClass {
        let (status, message) = match self {
            Self::Request(message) => (400, message.clone()),
            Self::Create { status, message } => (*status, message.clone()),
            Self::Answer(_) | Self::Stream(_) | Self::Chat => (500, self.to_string()),
        };
        let text = scope.redactor.redact_string(&message);
        status_class(status, &text).unwrap_or_else(|| plain_error(&text))
    }
}
