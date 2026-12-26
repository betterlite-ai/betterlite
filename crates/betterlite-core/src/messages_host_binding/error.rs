use thiserror::Error;

use crate::api::messages_thinking::response::ResponseJsonError;
use crate::edenai_messages::EdenAiMessagesError;
use crate::json_messages_policy::JsonMessagesPolicyError;
use crate::native_messages_hosts::error::HostError;

// every step of a host config fails the way its own policy fails; this only carries the failure across
#[derive(Debug, Error)]
pub enum MessagesHostError {
    #[error(transparent)]
    Host(#[from] HostError),
    #[error(transparent)]
    Eden(#[from] EdenAiMessagesError),
    #[error(transparent)]
    Json(#[from] JsonMessagesPolicyError),
    #[error(transparent)]
    Reply(#[from] ResponseJsonError),
}

impl MessagesHostError {
    #[must_use]
    pub const fn status_code(&self) -> Option<u16> {
        match self {
            Self::Host(error) => error.status_code(),
            Self::Eden(error) => error.status_code(),
            Self::Json(error) => error.status_code(),
            Self::Reply(error) => Some(error.status_code()),
        }
    }

    // LiteLLM raises its SDK error classes; the class only names the failure to its callers
    #[must_use]
    pub const fn class_name(&self) -> &'static str {
        match self {
            Self::Host(error) => error.class_name(),
            Self::Eden(error) => error.class_name(),
            Self::Json(error) => error.class_name(),
            Self::Reply(_) => "AnthropicError",
        }
    }
}
