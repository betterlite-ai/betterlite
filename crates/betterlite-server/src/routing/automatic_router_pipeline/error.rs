use std::fmt::Display;

use betterlite_error::error::details::{ApiDetails, ResponseDetails};
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_error::proxy_exception::ProxyException;

// why a call's cache-aware routing sources could not be gathered, so the classified model stands
#[derive(Debug, thiserror::Error)]
pub enum CacheHostError {
    #[error("the prompt cache pricing service is unavailable")]
    Pricing,
    #[error("the caller's model access rule could not be built")]
    Access(#[source] Box<ProxyException>),
}

pub(super) fn internal<E>(error: E) -> ErrorClass
where
    E: Display,
{
    tracing::warn!(%error, "automatic routing failed");
    failure(500, "automatic routing failed".to_owned())
}

pub(super) fn failure(status: u16, message: String) -> ErrorClass {
    let context = ErrorContext {
        message,
        model: None,
        provider: None,
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    };
    match status {
        400 => ErrorClass::BadRequest(Box::new(ResponseDetails::from(context))),
        403 => ErrorClass::PermissionDenied(Box::new(ResponseDetails::from(context))),
        500 => ErrorClass::InternalServer(Box::new(context)),
        503 => ErrorClass::ServiceUnavailable(Box::new(context)),
        _other => ErrorClass::Api(Box::new(ApiDetails { status, context })),
    }
}
