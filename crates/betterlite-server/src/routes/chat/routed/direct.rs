use futures_util::{StreamExt as _, stream};
use opentelemetry::{Context, context::FutureExt as _};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_router_ports::completion_ports::stream_codec::{Chunks, Live, stream_items};
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_completion::RouterCompletion;

use betterlite_sdk::router_completion::types::{AsyncAnswer, RouterError, RouterStream};

use crate::api::anthropic_messages_routes::errors::blocked::decision_object;
use crate::app::inference::router_routing::completion::completion_outcome;
use crate::app::inference::router_routing::failure::router_failure;
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use tokio_util::task::TaskTracker;

// litellm.acompletion(**data) with no router: the request's model and credentials on the shared SDK target
pub(super) struct ChatDirect {
    pub(super) router: Arc<RouterCompletion>,
    pub(super) tasks: TaskTracker,
    pub(super) logging: Arc<Mutex<LoggingState>>,
}

#[async_trait]
impl MessagesDispatch for ChatDirect {
    async fn dispatch(
        &self,
        data: JsonMap,
        logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        let model = data
            .get("model")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        let request = decision_object(&data);
        // The agent bridge receives only data, so it borrows the same pre-call state here.
        let handle = LoggingHandle {
            state: logging.unwrap_or_else(|| Arc::clone(&self.logging)),
            correlation: Arc::default(),
            deferred: Arc::default(),
        };
        let context = Context::current_with_value(Live::default());
        let target = &self.router.parts.async_target;
        let outcome = target
            .call(request, Some(&handle))
            .with_context(context.clone())
            .await
            .map_err(|error| router_failure(RouterError::from(error)))?;
        let answer = direct_answer(outcome, model, &context);
        completion_outcome(answer, &self.tasks)
    }
}

// what litellm.acompletion returned, a stream carrying the model it called and the provider's headers as its hidden params
fn direct_answer(outcome: CallOutcome, model: &str, context: &Context) -> AsyncAnswer {
    match outcome {
        CallOutcome::Response(body) | CallOutcome::ResponsesStream(body) => {
            AsyncAnswer::Response(Box::new(body))
        }
        CallOutcome::ChatStream(streamed) => {
            let headers = Json::Object(streamed.additional_headers);
            let hidden = JsonObject::from([
                (
                    "litellm_model_name".to_owned(),
                    Json::Text(model.to_owned()),
                ),
                ("additional_headers".to_owned(), headers),
            ]);
            AsyncAnswer::Stream(Box::new(DirectChunks {
                items: stream_items(streamed.model_response, context),
                hidden,
            }))
        }
    }
}

// CustomStreamWrapper over the chunks litellm.acompletion read, with the model it called as its hidden params
struct DirectChunks {
    items: Chunks,
    hidden: JsonObject,
}

#[async_trait]
impl RouterStream for DirectChunks {
    async fn next_chunk(&mut self) -> Result<Option<Json>, RouterError> {
        self.items.next().await.transpose()
    }

    async fn close(&mut self) {
        self.items = stream::empty().boxed();
    }

    fn hidden_params(&self) -> JsonObject {
        self.hidden.clone()
    }
}

mod tests;
