use betterlite_error::error::ErrorClass;
use betterlite_router::llm_classifier::call::ClassifierCallError;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_completion::types::RouterError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ClassifierPortError {
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    // boxed to keep the error under result_large_err's 128-byte limit
    #[error(transparent)]
    Router(Box<RouterError>),
    #[error(transparent)]
    Generic(#[from] GenericError),
    #[error("the classifier answer is not {0}")]
    Shape(&'static str),
}

impl From<RouterError> for ClassifierPortError {
    fn from(error: RouterError) -> Self {
        Self::Router(Box::new(error))
    }
}

// _is_classifier_timeout counts a litellm.Timeout, so only that class takes the circuit's timeout path
impl From<ClassifierPortError> for ClassifierCallError {
    fn from(error: ClassifierPortError) -> Self {
        let timed_out = match &error {
            ClassifierPortError::Router(router) => matches!(router.class, ErrorClass::Timeout(_)),
            ClassifierPortError::Generic(GenericError::Failed(failure)) => match &failure.cause {
                FailureCause::Class(class)
                | FailureCause::Messages { class, .. }
                | FailureCause::Hop { class, .. }
                | FailureCause::Context { class, .. } => matches!(class, ErrorClass::Timeout(_)),
                FailureCause::Passthrough(_) | FailureCause::Argument { .. } => false,
            },
            ClassifierPortError::Generic(GenericError::UnknownCallType(_))
            | ClassifierPortError::Json(_)
            | ClassifierPortError::Shape(_) => false,
        };
        if timed_out {
            Self::Timeout
        } else {
            Self::Failed {
                message: error.to_string(),
            }
        }
    }
}
