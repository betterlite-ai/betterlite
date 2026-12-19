use axum::response::Response;

use crate::api::fine_tuning_cancel::ports::{CancelError, proxy_exception, rate_limited_exception};
use crate::pre_call::failure::PreCallFailure;

// the two ways a step can stop the flow: a response it already built, or a refusal to report
pub(super) enum Failure {
    Response(Box<Response>),
    Refused(CancelError),
}

pub(super) const fn raised(class: &'static str, message: String) -> CancelError {
    CancelError::Raised {
        class,
        message,
        status: None,
    }
}

pub(super) fn refused_pre_call(failure: PreCallFailure) -> CancelError {
    match failure {
        PreCallFailure::Proxy(exception) => {
            CancelError::Proxy(Box::new(proxy_exception(*exception)))
        }
        PreCallFailure::RateLimited(limited) => {
            CancelError::Proxy(Box::new(rate_limited_exception(&limited)))
        }
        PreCallFailure::Http { status, detail } => CancelError::Http {
            status,
            detail: detail
                .as_str()
                .map_or_else(|| detail.to_string(), str::to_owned),
        },
    }
}
