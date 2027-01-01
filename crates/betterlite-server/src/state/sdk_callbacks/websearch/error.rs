use std::time::TryFromFloatSecsError;

use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_context::agentic_callback::error::AgenticHookError;
use betterlite_core::api::messages_native_execute::error::{MessagesExecuteError, RaisedException};
use betterlite_sdk::call_setup::hooks::HookError;
use betterlite_server_ops::search_call_routes::ports::SearchToolSourceError;
use betterlite_websearch::anthropic_followup::AnthropicFollowupError;
use betterlite_websearch::call_transformation::TransformationError;
use betterlite_websearch::chat_responses_followup::error::FollowupError;
use betterlite_websearch::loop_eligibility::LoopEligibilityError;
use betterlite_websearch::websearch_request_hooks::WebSearchError;
use thiserror::Error;

use super::CALLBACK_NAME;

#[derive(Debug, Error)]
pub enum CallbackError {
    #[error("cannot convert a websearch hook value: {0}")]
    Json(#[from] serde_json::Error),
    #[error("cannot read the caller's key from the hook kwargs")]
    Key(#[from] AuthError),
    #[error(transparent)]
    Tools(#[from] SearchToolSourceError),
    #[error(transparent)]
    Request(#[from] WebSearchError),
    #[error(transparent)]
    Gate(#[from] LoopEligibilityError),
    #[error(transparent)]
    Plan(#[from] AnthropicFollowupError),
    #[error(transparent)]
    Transformation(#[from] TransformationError),
    #[error(transparent)]
    Followup(#[from] FollowupError),
    #[error("the chat agentic loop's tools dict has no tool_calls")]
    MissingToolCalls,
    #[error("invalid search parameter {path}")]
    Parameter { path: String },
    #[error("the search tool's timeout is not a valid duration")]
    Timeout(#[from] TryFromFloatSecsError),
}

impl From<CallbackError> for HookError {
    fn from(error: CallbackError) -> Self {
        Self::Failed {
            hook: CALLBACK_NAME.to_owned(),
            message: error.to_string(),
        }
    }
}

impl From<CallbackError> for AgenticHookError {
    fn from(error: CallbackError) -> Self {
        Self::Failed {
            callback: CALLBACK_NAME.to_owned(),
            message: error.to_string(),
        }
    }
}

// a request the hook cannot read is the caller's input, so the Messages entry answers 400
impl From<CallbackError> for MessagesExecuteError {
    fn from(error: CallbackError) -> Self {
        Self::Raised(Box::new(RaisedException {
            class: "BadRequestError".to_owned(),
            message: error.to_string(),
            status: Some(400_u16),
            kind: None,
            param: None,
            code: None,
        }))
    }
}
