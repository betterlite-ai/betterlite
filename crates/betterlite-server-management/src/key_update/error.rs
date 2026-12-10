use crate::key_management::error::CaughtFailure;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use std::collections::BTreeMap;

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
