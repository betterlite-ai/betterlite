use std::collections::BTreeMap;

use betterlite_core::api::batch_create_route::text_of;
use betterlite_core::api::response_id_traversal::response_id::ResponseRewriteError;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_error::openai::sdk_body;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_provider::api::fine_tuning_dispatch::failure::{
    ClassResponse, FailureView, TuningFailure, class_for, failure_view,
};
use betterlite_reporting::bug_report::notice::strip_bug_report_notice;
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
    pub(super) param: Option<String>,
}

// a typed class keeps its name, message and status, as the router re-raises the deployment's exception; anything else is a bare Exception
impl From<GenericError> for Raised {
    fn from(error: GenericError) -> Self {
        if let GenericError::Failed(failure) = &error
            && let FailureCause::Class(class)
            | FailureCause::Messages { class, .. }
            | FailureCause::Hop { class, .. } = &failure.cause
        {
            let name = if let ErrorClass::Api(details) = class
                && matches!(
                    details.context.provider.as_deref(),
                    Some("openai" | "azure")
                ) {
                class_for(details.status)
            } else if let ErrorClass::PermissionDenied(details) = class {
                class_for(details.status.0)
            } else {
                class_name(class)
            };
            return Self {
                class: name,
                message: class_message(class),
                status: class_status(class),
                param: sdk_body(class).and_then(|body| body.param),
            };
        }
        Self {
            class: EXCEPTION,
            message: error.to_string(),
            status: None,
            param: None,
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
                param: raised
                    .response
                    .as_ref()
                    .and_then(ClassResponse::sdk_fields)
                    .and_then(|fields| text_of(fields, "param")),
            },
            FailureView::ValueError(message) => Self {
                class: VALUE_ERROR,
                message,
                status: None,
                param: None,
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
            param: None,
        }
    }
}

impl From<serde_json::Error> for Raised {
    fn from(error: serde_json::Error) -> Self {
        Self {
            class: EXCEPTION,
            message: error.to_string(),
            status: None,
            param: None,
        }
    }
}

impl From<Raised> for TuningError {
    fn from(raised: Raised) -> Self {
        if let (Some(param), Some(status)) = (raised.param, raised.status)
            && param != "None"
        {
            // The route's Raised variant has no param. Its Proxy variant preserves the provider field.
            return Self::Proxy(Box::new(ProxyException::new(ProxyExceptionInit {
                message: strip_bug_report_notice(&raised.message).to_owned(),
                error_type: "internal_server_error".to_owned(),
                param: Some(param),
                code: ExceptionCode::Status(i64::from(status)),
                headers: BTreeMap::new(),
                openai_code: None,
                provider_specific_fields: BTreeMap::new(),
            })));
        }
        Self::Raised {
            class: raised.class,
            message: raised.message,
            status: raised.status,
        }
    }
}

impl From<Raised> for CancelError {
    fn from(raised: Raised) -> Self {
        Self::from(TuningError::from(raised))
    }
}
