use std::collections::BTreeMap;

use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};

// LiteLLM's except block reads getattr(e, "param", "None"), so an exception without one names the string None
pub const PARAM_NONE: &str = "None";

// the scope seam's failure, split by how LiteLLM's except block renders it
#[derive(Debug, thiserror::Error)]
pub enum ScopeFailure {
    // validate_key_list_check's own ProxyException, already shaped for the wire
    #[error(transparent)]
    Proxy(Box<ProxyException>),
    // a bare HTTPException(403), such as the key-info denial
    #[error("{0}")]
    Forbidden(String),
    // any other exception, including a repository failure
    #[error("{0}")]
    Read(String),
}

// HTTPException's detail becomes the message and its status the code, under the internal_server_error type
pub fn http_exception(message: String, status: u16) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message,
        error_type: ProxyErrorTypes::InternalServerError.to_string(),
        param: Some(String::from(PARAM_NONE)),
        code: ExceptionCode::Status(i64::from(status)),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

// LiteLLM prefixes every exception that is not an HTTPException or ProxyException this way
pub fn authentication_error(message: String) -> ProxyException {
    http_exception(format!("Authentication Error, {message}"), 500)
}

pub fn scope_exception(failure: ScopeFailure) -> ProxyException {
    match failure {
        ScopeFailure::Proxy(exception) => *exception,
        ScopeFailure::Forbidden(message) => http_exception(message, 403),
        ScopeFailure::Read(message) => authentication_error(message),
    }
}
