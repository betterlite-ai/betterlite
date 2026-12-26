use std::time::TryFromFloatSecsError;

use betterlite_error::error::{ErrorClass, ErrorContext, class_message};
use thiserror::Error;

use crate::router_core::error::RoutingError;
use crate::routing_retries::attempt::ProviderFailure;
use crate::routing_retries::error::RetryError;
use crate::routing_timeouts::error::TimeoutError;

// The exception a fallback walk carries: the provider's own class, or a routing, timeout or backoff failure the retries raised.
#[derive(Debug, Error)]
pub enum FallbackError {
    // the latest failed attempt: the provider error, which keeps the status and code its family maps, and the deployment it stamped
    #[error("{}", class_message(&.0.error))]
    Provider(Box<ProviderFailure>),
    #[error(transparent)]
    Routing(#[from] Box<RoutingError>),
    #[error(transparent)]
    Timeout(#[from] TimeoutError),
    #[error("the retry backoff of {seconds} seconds is not a duration")]
    Backoff {
        seconds: f64,
        #[source]
        source: TryFromFloatSecsError,
    },
    #[error("the request field {field} must be {expected}")]
    InvalidField {
        field: String,
        expected: &'static str,
    },
    // a successor the engine does not execute, which only the order and failover owners produce
    #[error("the {feature} fallback successor is not executed by the fallback engine")]
    Unsupported { feature: &'static str },
}

impl FallbackError {
    // the exception the event and header services read, with a plain error wearing the unclassified family
    #[must_use]
    pub fn class(&self) -> ErrorClass {
        match self {
            Self::Provider(failure) => failure.error.clone(),
            Self::Routing(_)
            | Self::Timeout(_)
            | Self::Backoff { .. }
            | Self::InvalidField { .. }
            | Self::Unsupported { .. } => ErrorClass::Unclassified(Box::new(ErrorContext {
                message: self.to_string(),
                model: None,
                provider: None,
                max_retries: None,
                num_retries: None,
                body_type: None,
                body_param: None,
                body_code: None,
            })),
        }
    }
}

impl From<RetryError> for FallbackError {
    fn from(failure: RetryError) -> Self {
        match failure {
            RetryError::Provider(attempt) => Self::Provider(attempt),
            RetryError::Routing(error) => Self::Routing(error),
            RetryError::Timeout(error) => Self::Timeout(error),
            RetryError::Backoff { seconds, source } => Self::Backoff { seconds, source },
        }
    }
}
