use axum::response::Response;

use super::super::ports::{TuningError, proxy_exception, rate_limited_exception};
use crate::pre_call::failure::PreCallFailure;

// the two ways a step can stop the flow: a response it already built, or a refusal to report
pub(super) enum Failure {
    Response(Box<Response>),
    Refused(TuningError),
}

pub(super) const fn raised(class: &'static str, message: String) -> TuningError {
    TuningError::Raised {
        class,
        message,
        status: None,
    }
}

pub(super) fn refused_pre_call(failure: PreCallFailure) -> TuningError {
    match failure {
        PreCallFailure::Proxy(exception) => {
            TuningError::Proxy(Box::new(proxy_exception(*exception)))
        }
        PreCallFailure::RateLimited(limited) => {
            TuningError::Proxy(Box::new(rate_limited_exception(&limited)))
        }
        PreCallFailure::Http { status, detail } => TuningError::Http {
            status,
            detail: detail
                .as_str()
                .map_or_else(|| detail.to_string(), str::to_owned),
        },
    }
}
