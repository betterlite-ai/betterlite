use crate::key_access::error::DetailShape;
use crate::key_management::error::CaughtFailure;
use crate::key_reassignment::error::KeyReassignmentError;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use std::collections::BTreeMap;

// The existing-key read answers with its own status, type and param: a missing token is the 404 on `key`,
// a missing or ambiguous alias the 404 or 400 on `key_alias`.
#[must_use]
pub fn resolve_failure(error: KeyReassignmentError) -> CaughtFailure {
    if let Some(proxy) = error.proxy_exception() {
        return CaughtFailure::Proxy(Box::new(proxy));
    }
    let (status, shape) = error.response();
    match (status, shape) {
        (Some(status), Some(DetailShape::Text)) => CaughtFailure::Http {
            status,
            detail: crate::key_management::error::DetailValue::Text(error.to_string()),
        },
        (Some(status), Some(DetailShape::Error)) => CaughtFailure::Http {
            status,
            detail: crate::key_management::error::DetailValue::Error(error.to_string()),
        },
        (Some(_), None) | (None, _) => CaughtFailure::Failure {
            class: "Exception",
            message: error.to_string(),
        },
    }
}

#[must_use]
pub fn caught(failure: CaughtFailure) -> ProxyException {
    let status = match failure {
        CaughtFailure::Proxy(proxy) => return *proxy,
        CaughtFailure::Http { status, .. } => status,
        CaughtFailure::Failure { .. } => 400,
    };
    ProxyException::new(ProxyExceptionInit {
        message: "Authentication Error: key update failed".to_owned(),
        error_type: "auth_error".to_owned(),
        param: Some("None".to_owned()),
        code: ExceptionCode::Status(i64::from(status)),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}
