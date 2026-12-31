use futures_util::{StreamExt as _, stream};
use opentelemetry::{Context, context::FutureExt as _};
use std::sync::{Arc, Mutex};

use crate::app::inference::failure_logging::call_exception;
use async_trait::async_trait;
use betterlite_logging::logging_failure::FailureReport;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_router::router_observations::logged::model_info_id;
use betterlite_router_ports::completion_ports::stream_codec::{Chunks, Live, stream_items};
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_completion::types::{AsyncAnswer, RouterError, RouterStream};

use crate::api::anthropic_messages_routes::errors::blocked::decision_object;
use crate::app::inference::router_routing::completion::{CompletionCall, completion_outcome};
use crate::app::inference::router_routing::failure::router_failure;
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};

// litellm.acompletion(**data) with no router: the request's model and credentials on the shared SDK target
#[async_trait]
impl MessagesDispatch for CompletionCall {
    async fn dispatch(
        &self,
        data: JsonMap,
        logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        let request = decision_object(&data);
        let model = request.get("model").cloned().unwrap_or(Json::Null);
        // The agent bridge receives only data, so it borrows the same pre-call state here.
        let handle = LoggingHandle {
            state: logging.unwrap_or_else(|| Arc::clone(&self.logging)),
            correlation: Arc::default(),
            deferred: Arc::default(),
        };
        let context = Context::current_with_value(Live::default());
        let direct = model_info_id(&request).is_none();
        let target = &self.router.parts.async_target;
        let result = target
            .call(request, Some(&handle))
            .with_context(context.clone())
            .await;
        if let Err(error) = &result
            && direct
        {
            let message = self.redactor.redact_internal_details(&error.to_string());
            let status = Some(error.class.metadata().status_code);
            let report = FailureReport {
                exception: Arc::new(call_exception(&message, status, &[])),
                traceback: String::new(),
                start_time: None,
                end_time: Some(self.router.parts.clock.now()),
            };
            self.failure.log_call(&handle.state, report).await;
        }
        let outcome = result.map_err(|error| router_failure(RouterError::from(error)))?;
        let answer = direct_answer(outcome, model, &context);
        completion_outcome(answer, &self.tasks, &self.redactor)
    }
}

// what litellm.acompletion returned, a stream carrying the model it called and the provider's headers as its hidden params
fn direct_answer(outcome: CallOutcome, model: Json, context: &Context) -> AsyncAnswer {
    match outcome {
        CallOutcome::Response(body) | CallOutcome::ResponsesStream(body) => {
            AsyncAnswer::Response(Box::new(body))
        }
        CallOutcome::ChatStream(streamed) => {
            let headers = Json::Object(streamed.additional_headers);
            let hidden = JsonObject::from([
                ("litellm_model_name".to_owned(), model),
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
        self.items
            .next()
            .await
            .transpose()
            .map_err(|failed| *failed.error)
    }

    async fn close(&mut self) {
        self.items = stream::empty().boxed();
    }

    fn hidden_params(&self) -> JsonObject {
        self.hidden.clone()
    }
}

mod tests;
