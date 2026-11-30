use axum::response::Response;

use crate::api::fine_tuning_cancel::ports::{CancelError, proxy_exception};
use crate::pre_call::failure::PreCallFailure;

// the two ways a step can stop the flow: a response it already built, or a refusal to report
pub(super) enum Failure {
    Response(Response),
    Refused(CancelError),
}

pub(super) fn http(status: u16, detail: String) -> CancelError {
    CancelError::Http { status, detail }
}

pub(super) fn raised(class: &'static str, message: String) -> CancelError {
    CancelError::Raised {
        class,
        message,
        status: None,
    }
}

pub(super) fn refused_pre_call(failure: PreCallFailure) -> CancelError {
    match failure {
        PreCallFailure::Proxy(failure) | PreCallFailure::RateLimited(failure) => {
            CancelError::Proxy(Box::new(proxy_exception(failure)))
        }
        PreCallFailure::Http { status, detail } => CancelError::Http {
            status,
            detail: detail
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| detail.to_string()),
        },
    }
}
