use std::collections::HashSet;
use std::error::Error;
use std::io;
use std::iter::successors;
use std::ptr;
use std::sync::Arc;

use rmcp::ServiceError;

use crate::client::cleanup::failure::{ErrorContext, ReadTimeout, SDK_READ_TIMEOUT_CODE};
use crate::client::http_transport::error::McpHttpError;
use crate::client::sdk_runtime::convert::protocol_failure;
use crate::client::sdk_transport::error::SdkError;
use crate::client::sessions::error::{McpFailure, SessionError};
use crate::client::sessions::stream::StreamFailure;
use crate::credential_contracts::errors::CredError;

pub(super) fn causes<'error>(
    error: &'error (dyn Error + 'static),
) -> impl Iterator<Item = &'error (dyn Error + 'static)> {
    successors(Some(error), |current| next_source(*current)).scan(HashSet::new(), |seen, cause| {
        seen.insert(ptr::from_ref(cause).cast::<()>())
            .then_some(cause)
    })
}

fn next_source<'error>(
    error: &'error (dyn Error + 'static),
) -> Option<&'error (dyn Error + 'static)> {
    if let Some(source) = error.downcast_ref::<Arc<SdkError>>() {
        return Some(source.as_ref());
    }
    if let Some(source) = error.downcast_ref::<Arc<McpHttpError>>() {
        return Some(source.as_ref());
    }
    if let Some(source) = error.downcast_ref::<Arc<io::Error>>() {
        return Some(source.as_ref());
    }
    if let Some(source) = error.downcast_ref::<Arc<StreamFailure<SdkError>>>() {
        return Some(source.as_ref());
    }
    if let Some(source) = error.downcast_ref::<Box<CredError>>() {
        return Some(source.as_ref());
    }
    if let Some(source) = error.downcast_ref::<io::Error>() {
        return source
            .get_ref()
            .map(|inner| -> &(dyn Error + 'static) { inner });
    }
    error.source()
}

pub(super) fn is_cancelled(error: &(dyn Error + 'static)) -> bool {
    matches!(
        error.downcast_ref::<SessionError<SdkError>>(),
        Some(SessionError::Cancelled)
    ) || matches!(
        error.downcast_ref::<ServiceError>(),
        Some(ServiceError::Cancelled { .. })
    ) || matches!(
        error.downcast_ref::<SdkError>(),
        Some(SdkError::Service(ServiceError::Cancelled { .. }))
    )
}

pub(super) fn is_read_timeout(error: &(dyn Error + 'static)) -> bool {
    if error.is::<ReadTimeout>()
        || matches!(
            error.downcast_ref::<SessionError<SdkError>>(),
            Some(SessionError::ReadTimeout(_))
        )
        || matches!(
            error.downcast_ref::<ServiceError>(),
            Some(ServiceError::Timeout { .. })
        )
    {
        return true;
    }
    let protocol = error.downcast_ref::<SdkError>().and_then(protocol_failure);
    let failure = error.downcast_ref::<McpFailure>().or(protocol.as_ref());
    failure.is_some_and(|value| {
        value.code == SDK_READ_TIMEOUT_CODE && value.context == Some(ErrorContext::Timeout)
    })
}
