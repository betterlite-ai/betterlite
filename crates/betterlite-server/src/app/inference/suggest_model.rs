mod tests;

use std::sync::{Arc, PoisonError};
use std::time::Instant;

use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::error::{CallError, plain_error};
use betterlite_sdk::call_wrapper::ports::WrapperClock as _;
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime;
use betterlite_server_ops::policy_catalog_routes::sdk::{
    CompletionError, SdkSuggestModel, arguments, first_tool,
};
use betterlite_server_ops::policy_catalog_routes::{
    PolicySuggestModel, SuggestModelError, SuggestModelReply, SuggestModelRequest,
};
use thiserror::Error;

use crate::app::inference::own_call_logging::{OwnCallLogging, OwnCallLoggingError};
use crate::app::inference::router_completion::chat_target::ChatTarget;
use crate::app::inference::shadow_eval::sdk_call::{direct_target, sdk_acompletion};
use crate::server::error::ChatCallsError;
use crate::state::ServerState;

const STREAMED: &str = "the policy suggestion answered a stream";

#[derive(Debug, Error)]
pub enum ChatSuggestError {
    #[error("the chat calls cannot be built: {0}")]
    Calls(#[source] Arc<ChatCallsError>),
    #[error(transparent)]
    Logging(#[from] OwnCallLoggingError),
    #[error(transparent)]
    Arguments(#[from] serde_json::Error),
    #[error(transparent)]
    Call(#[from] CallError),
    #[error(transparent)]
    Reply(#[from] CompletionError),
}

// AiPolicySuggester.suggest's litellm.acompletion, which gets no logging object and so builds its own
pub(crate) struct ChatSuggestModel {
    // get_supported_openai_params, which the route asks before any call
    params: SdkSuggestModel,
    // a setup failure answers each suggestion with its error, so the template list stays mounted
    call: Result<SuggestCall, ChatSuggestError>,
}

struct SuggestCall {
    target: ChatTarget,
    runtime: Runtime,
    logging: OwnCallLogging,
}

impl ChatSuggestModel {
    pub(crate) fn for_server(state: &Arc<ServerState>) -> Self {
        let call = state
            .chat_calls()
            .map_err(ChatSuggestError::Calls)
            .and_then(|calls| {
                Ok(SuggestCall {
                    logging: OwnCallLogging::for_server(state)?,
                    target: direct_target(state, calls),
                    runtime: Runtime {
                        start: Instant::now(),
                    },
                })
            });
        Self {
            params: SdkSuggestModel::new(
                state.shared.http.clone(),
                state.shared.environment.clone(),
                &state.shared.model_cost,
            ),
            call,
        }
    }
}

impl SuggestCall {
    async fn suggest(
        &self,
        request: &SuggestModelRequest,
    ) -> Result<SuggestModelReply, ChatSuggestError> {
        let mut suggestion = arguments(request)?;
        let handle = self.logging.start_dispatch(&mut suggestion)?;
        let start = handle
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .start_time;
        let call = sdk_acompletion(&self.target, &self.runtime, &handle, &suggestion);
        let outcome = Box::pin(call).await;
        let end = self.runtime.now();
        let error = match outcome {
            Ok(CallOutcome::Response(body)) => {
                self.logging
                    .served(&handle, SuccessResult::Chat(body.clone()), end);
                return Ok(first_tool(CallOutcome::Response(body))?);
            }
            Ok(CallOutcome::ChatStream(_) | CallOutcome::ResponsesStream(_)) => {
                CallError::from(plain_error(STREAMED))
            }
            Err(error) => error,
        };
        // the call step's should_run_logging keeps one failure when the target already logged this one
        self.logging.failed(&handle, &error, start, end).await;
        Err(ChatSuggestError::Call(error))
    }
}

impl PolicySuggestModel for ChatSuggestModel {
    fn supported_params(&self, model: &str, provider: Option<&str>) -> Option<Vec<String>> {
        self.params.supported_params(model, provider)
    }

    async fn select_templates(
        &self,
        request: &SuggestModelRequest,
    ) -> Result<SuggestModelReply, SuggestModelError> {
        let message = match &self.call {
            Ok(call) => match Box::pin(call.suggest(request)).await {
                Ok(reply) => return Ok(reply),
                Err(error) => error.to_string(),
            },
            Err(error) => error.to_string(),
        };
        Err(SuggestModelError { message })
    }
}
