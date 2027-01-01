use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::interactions::create::error::operation::{ClassScope, OperationFailure};
use betterlite_core::api::responses_handler::operation::AsyncResponsesOperation;
use betterlite_core::api::responses_handler::streams::{
    AsyncResponsesAnswer, AsyncResponsesEventStream, ResponsesAnswer,
};
use betterlite_core::api::responses_stream_driver::source::PayloadSource;
use betterlite_core::api::responses_stream_primitives::error_fields::StreamErrorObject;
use betterlite_core::api::responses_stream_primitives::failure::map_stream_error_to_exception;
use betterlite_core::api::responses_transform::request::ResponsesRequest;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::responses_event_records::records::ResponsesAPIStreamingResponse as Event;
use betterlite_sdk::call_wrapper::error::plain_error;

use crate::api::responses_routes::provider::bridge::{Bridged, BridgedError, run};
use crate::app::inference::sdk_hooks::messages::status_class;
use crate::server::chat_setup::entry::RowInputs;
use crate::state::ServerState;

const DONE: &[u8] = b"[DONE]";

// litellm.aresponses for an interaction create on a provider with no interactions config, answered by the /v1/responses route's own create
pub(crate) struct ResponsesBridge {
    pub(super) state: Arc<ServerState>,
    pub(super) rows: Arc<RowInputs>,
    // the authenticated caller, whose tool-call view the Responses provider reads
    pub(super) caller: Option<Arc<UserAPIKeyAuth>>,
}

// the typed events of a live provider stream, one per payload; an error event ends the stream with the class LiteLLM maps it to
struct LiveEvents {
    source: Box<dyn PayloadSource>,
    state: Arc<ServerState>,
    model: String,
    provider: String,
}

fn object_at(fields: &JsonObject, name: &str) -> JsonObject {
    match fields.get(name) {
        Some(Json::Object(inner)) => inner.clone(),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            JsonObject::new()
        }
    }
}

// the error object of an error or response.failed event; an error event with no nested error is its own object
fn failure_fields(fields: &JsonObject) -> Option<JsonObject> {
    let Some(Json::Text(kind)) = fields.get("type") else {
        return None;
    };
    match kind.as_str() {
        "error" => {
            let nested = object_at(fields, "error");
            if !nested.is_empty() {
                return Some(nested);
            }
            let mut flat = fields.clone();
            flat.shift_remove("type");
            Some(flat)
        }
        "response.failed" => Some(object_at(&object_at(fields, "response"), "error")),
        _ => None,
    }
}

#[async_trait]
impl AsyncResponsesEventStream for LiveEvents {
    type Error = BridgedError;

    async fn next_event(&mut self) -> Option<Result<Event, BridgedError>> {
        let payload = self.source.next_payload().await?;
        let bytes = match payload {
            Ok(bytes) => bytes,
            Err(error) => return Some(Err(BridgedError::Stream(error))),
        };
        if bytes.as_slice() == DONE {
            return None;
        }
        if let Ok(fields) = serde_json::from_slice::<JsonObject>(&bytes)
            && let Some(failure) = failure_fields(&fields)
        {
            let class = map_stream_error_to_exception(
                StreamErrorObject::Mapping(&failure),
                &self.model,
                &self.provider,
                &self.state.executor.redactor,
            );
            return Some(Err(BridgedError::Event(class)));
        }
        Some(serde_json::from_slice(&bytes).map_err(BridgedError::Decode))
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
        match run(&self.state, &self.rows, self.caller.as_deref(), request).await? {
            Bridged::Response(response) => Ok(ResponsesAnswer::Complete(response)),
            Bridged::Live(source) => {
                let provider = request
                    .model
                    .split_once('/')
                    .map_or("openai", |(name, _)| name);
                let events: Box<dyn AsyncResponsesEventStream<Error = BridgedError>> =
                    Box::new(LiveEvents {
                        source,
                        state: Arc::clone(&self.state),
                        model: request.model.clone(),
                        provider: provider.to_owned(),
                    });
                Ok(ResponsesAnswer::Stream(events))
            }
        }
    }
}

impl OperationFailure for BridgedError {
    fn operation_class(&self, scope: &ClassScope<'_>) -> ErrorClass {
        let status = match self {
            Self::Create(error) => return error.operation_class(scope),
            Self::Generic(error) => return error.class(),
            Self::Event(class) => return class.clone(),
            Self::Resolution(_) => 400,
            Self::Logging(_)
            | Self::Answer(_)
            | Self::Synthetic(_)
            | Self::Stream(_)
            | Self::Decode(_)
            | Self::Chat => 500,
        };
        let text = scope.redactor.redact_string(&self.to_string());
        status_class(status, &text).unwrap_or_else(|| plain_error(&text))
    }
}
