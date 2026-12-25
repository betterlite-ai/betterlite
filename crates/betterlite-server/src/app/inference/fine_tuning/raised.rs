use betterlite_core::api::response_id_traversal::response_id::ResponseRewriteError;
use betterlite_error::error::class_message;
use betterlite_provider::api::fine_tuning_dispatch::failure::{
    FailureView, TuningFailure, failure_view,
};
use betterlite_sdk::call_wrapper::error::{class_name, class_status};
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};

use crate::api::fine_tuning_cancel::ports::CancelError;
use crate::api::fine_tuning_routes::ports::TuningError;

// a raise that is no typed class reaches the route as Python's bare Exception
pub(super) const EXCEPTION: &str = "Exception";
const VALUE_ERROR: &str = "ValueError";

// what the router or the SDK raised, as the route's caught mapping reads it
pub(super) struct Raised {
    pub(super) class: &'static str,
    pub(super) message: String,
    pub(super) status: Option<u16>,
}

// a typed class keeps its name, message and status, as the router re-raises the deployment's exception; anything else is a bare Exception
impl From<GenericError> for Raised {
    fn from(error: GenericError) -> Self {
        if let GenericError::Failed(failure) = &error
            && let FailureCause::Class(class)
            | FailureCause::Messages { class, .. }
            | FailureCause::Hop { class, .. } = &failure.cause
        {
            return Self {
                class: class_name(class),
                message: class_message(class),
                status: class_status(class),
            };
        }
        Self {
            class: EXCEPTION,
            message: error.to_string(),
            status: None,
        }
    }
}

// the class, message and status the Python binding raises for the same SDK failure; a ValueError carries no status
impl From<FailureView> for Raised {
    fn from(view: FailureView) -> Self {
        match view {
            FailureView::Class(raised) => Self {
                class: raised.class,
                message: raised.message,
                status: raised.status,
            },
            FailureView::ValueError(message) => Self {
                class: VALUE_ERROR,
                message,
                status: None,
            },
        }
    }
}

// the SDK's own failure, decided once below PyO3
impl From<TuningFailure> for Raised {
    fn from(failure: TuningFailure) -> Self {
        Self::from(failure_view(&failure))
    }
}

impl From<ResponseRewriteError> for Raised {
    fn from(error: ResponseRewriteError) -> Self {
        Self {
            class: EXCEPTION,
            message: error.to_string(),
            status: None,
        }
    }
}

impl From<serde_json::Error> for Raised {
    fn from(error: serde_json::Error) -> Self {
        Self {
            class: EXCEPTION,
            message: error.to_string(),
            status: None,
        }
    }
}

impl From<Raised> for TuningError {
    fn from(raised: Raised) -> Self {
        Self::Raised {
            class: raised.class,
            message: raised.message,
            status: raised.status,
        }
    }
}

impl From<Raised> for CancelError {
    fn from(raised: Raised) -> Self {
        Self::Raised {
            class: raised.class,
            message: raised.message,
            status: raised.status,
        }
    }
}
