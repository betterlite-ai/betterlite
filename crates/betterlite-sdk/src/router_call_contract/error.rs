use std::sync::Arc;

use betterlite_core::api::messages_native_execute::error::MessagesExecuteError;
use betterlite_core::api::passthrough_call::PassthroughCallError;
use betterlite_error::error::{ErrorClass, class_message};
use thiserror::Error;

use crate::call_wrapper::error::plain_error;
use crate::call_wrapper::response_headers::ResponseHeaders;
use crate::router_passthrough::logging::HopError;

#[derive(Debug, Error)]
pub enum GenericError {
    #[error("no executor is registered for the call type {0}")]
    UnknownCallType(String),
    #[error(transparent)]
    Failed(Box<GenericFailure>),
}

// The exception LiteLLM stamps with the two deployment ids its retry and cooldown checks read.
#[derive(Debug, Error)]
#[error("{cause}")]
pub struct GenericFailure {
    #[source]
    pub cause: FailureCause,
    pub failed_deployment_id: Option<String>,
    pub retry_skip_deployment_id: Option<String>,
    // the provider's headers when a provider answered the failure
    pub response_headers: Option<Box<ResponseHeaders>>,
}

#[derive(Debug, Error)]
pub enum FailureCause {
    #[error("{}", class_message(.0))]
    Class(ErrorClass),
    #[error(transparent)]
    Passthrough(PassthroughCallError),
    #[error("the {key} argument is not {expected}")]
    Argument { key: String, expected: &'static str },
    #[error("{}", class_message(.class))]
    Messages {
        class: ErrorClass,
        #[source]
        error: Arc<MessagesExecuteError>,
    },
    #[error("{}", class_message(.class))]
    Hop {
        class: ErrorClass,
        #[source]
        error: Arc<HopError>,
    },
}

impl FailureCause {
    // the class a retry, a cooldown or a route reads; a pass-through or argument failure is a bare Exception, so a plain class
    #[must_use]
    pub fn class(&self) -> ErrorClass {
        match self {
            Self::Class(class) | Self::Messages { class, .. } | Self::Hop { class, .. } => {
                class.clone()
            }
            Self::Passthrough(error) => plain_error(&error.to_string()),
            Self::Argument { key, expected } => {
                plain_error(&format!("the {key} argument is not {expected}"))
            }
        }
    }
}

impl From<ErrorClass> for GenericError {
    fn from(class: ErrorClass) -> Self {
        Self::Failed(Box::new(GenericFailure {
            cause: FailureCause::Class(class),
            failed_deployment_id: None,
            retry_skip_deployment_id: None,
            response_headers: None,
        }))
    }
}

impl From<PassthroughCallError> for GenericError {
    fn from(error: PassthroughCallError) -> Self {
        Self::Failed(Box::new(GenericFailure {
            cause: FailureCause::Passthrough(error),
            failed_deployment_id: None,
            retry_skip_deployment_id: None,
            response_headers: None,
        }))
    }
}

impl From<FailureCause> for GenericError {
    fn from(cause: FailureCause) -> Self {
        Self::Failed(Box::new(GenericFailure {
            cause,
            failed_deployment_id: None,
            retry_skip_deployment_id: None,
            response_headers: None,
        }))
    }
}

impl GenericError {
    // the class the failure is raised as, which the deployment hooks and the route's answer read
    #[must_use]
    pub fn class(&self) -> ErrorClass {
        match self {
            Self::Failed(failure) => failure.cause.class(),
            Self::UnknownCallType(_) => plain_error(&self.to_string()),
        }
    }
}

impl FailureCause {
    // a cause with no class of its own is a plain Exception carrying its message
    #[must_use]
    pub fn class(&self) -> ErrorClass {
        match self {
            Self::Class(class) | Self::Messages { class, .. } | Self::Hop { class, .. } => {
                class.clone()
            }
            Self::Passthrough(_) | Self::Argument { .. } => plain_error(&self.to_string()),
        }
    }
}
