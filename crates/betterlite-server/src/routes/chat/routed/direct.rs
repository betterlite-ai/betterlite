use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::error::{CallError, plain_error};
use betterlite_sdk::completion_request::ports::ProviderLookup;
use betterlite_sdk::router_completion::types::{AsyncAnswer, RouterError};
use secrecy::SecretString;

use crate::app::inference::completion_target::Client;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_routing::completion::completion_outcome;
use crate::app::inference::router_routing::failure::{class_failure, router_failure};
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::state::ServerState;

const UNBUILT_STREAM: &str = "a streamed chat call without a router is not built";

// litellm.acompletion(**data) with no router: the client's own model, api_base and api_key
pub(super) struct ChatDirect {
    pub(super) server: Arc<ServerState>,
}

#[async_trait]
impl MessagesDispatch for ChatDirect {
    async fn dispatch(
        &self,
        data: JsonMap,
        _logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        let calls = self
            .server
            .chat_calls()
            .map_err(|error| class_failure(&plain_error(&error.to_string())))?;
        let text = |key: &str| data.get(key).and_then(JsonValue::as_str);
        let api_key = text("api_key").map(str::to_owned).map(SecretString::from);
        let lookup = ProviderLookup {
            model: text("model").unwrap_or_default(),
            custom_llm_provider: text("custom_llm_provider"),
            api_base: text("api_base"),
            api_key: api_key.as_ref(),
        };
        let request: RequestMap = converted(&data).map_err(|class| class_failure(&class))?;
        let client = Client::over_calls(&self.server, Arc::clone(&calls));
        let outcome = Box::pin(client.invoke_with(&lookup, request, calls))
            .await
            .map_err(|error| router_failure(RouterError::from(CallError::from(error))))?;
        let tasks = &self.server.shared.http.tracker;
        match outcome {
            CallOutcome::Response(body) => {
                completion_outcome(AsyncAnswer::Response(Box::new(body)), tasks)
            }
            CallOutcome::ChatStream(_) | CallOutcome::ResponsesStream(_) => {
                Err(class_failure(&plain_error(UNBUILT_STREAM)))
            }
        }
    }
}
