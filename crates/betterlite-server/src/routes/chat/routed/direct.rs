use std::sync::{Arc, Mutex};
use std::vec::IntoIter;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_router_ports::completion_ports::stream_codec::stream_items;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::state::LoggingHandle;

use betterlite_sdk::router_completion::types::{AsyncAnswer, RouterError, RouterStream};

use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_routing::completion::completion_outcome;
use crate::app::inference::router_routing::failure::{class_failure, router_failure};
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::state::ServerState;

// litellm.acompletion(**data) with no router: the request's model and credentials on the shared SDK target
pub(super) struct ChatDirect {
    pub(super) server: Arc<ServerState>,
    pub(super) logging: Arc<Mutex<LoggingState>>,
}

#[async_trait]
impl MessagesDispatch for ChatDirect {
    async fn dispatch(
        &self,
        data: JsonMap,
        logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        let calls = router_calls(&self.server)
            .map_err(|error| class_failure(&plain_error(&error.to_string())))?;
        let model = data
            .get("model")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        let request: RequestMap = converted(&data).map_err(|class| class_failure(&class))?;
        // The agent bridge receives only data, so it borrows the same pre-call state here.
        let handle = LoggingHandle {
            state: logging.unwrap_or_else(|| Arc::clone(&self.logging)),
            correlation: Arc::default(),
            deferred: Arc::default(),
        };
        let target = &calls.completion.parts.async_target;
        let outcome = target
            .call(request, Some(&handle))
            .await
            .map_err(|error| router_failure(RouterError::from(error)))?;
        let answer = direct_answer(outcome, model);
        completion_outcome(answer, &self.server.shared.http.tracker)
    }
}

// what litellm.acompletion returned, a stream carrying the model it called and the provider's headers as its hidden params
fn direct_answer(outcome: CallOutcome, model: &str) -> AsyncAnswer {
    match outcome {
        CallOutcome::Response(body) | CallOutcome::ResponsesStream(body) => {
            AsyncAnswer::Response(Box::new(body))
        }
        CallOutcome::ChatStream(streamed) => {
            let mut hidden = JsonObject::new();
            hidden.insert(
                "litellm_model_name".to_owned(),
                Json::Text(model.to_owned()),
            );
            let headers = Json::Object(streamed.additional_headers);
            hidden.insert("additional_headers".to_owned(), headers);
            AsyncAnswer::Stream(Box::new(DirectChunks {
                items: stream_items(streamed.model_response).into_iter(),
                hidden,
            }))
        }
    }
}

// CustomStreamWrapper over the chunks litellm.acompletion read, with the model it called as its hidden params
struct DirectChunks {
    items: IntoIter<Json>,
    hidden: JsonObject,
}

#[async_trait]
impl RouterStream for DirectChunks {
    async fn next_chunk(&mut self) -> Result<Option<Json>, RouterError> {
        Ok(self.items.next())
    }

    // the chunks were read before the stream was handed on, so there is no connection to release
    async fn close(&mut self) {}

    fn hidden_params(&self) -> JsonObject {
        self.hidden.clone()
    }
}
