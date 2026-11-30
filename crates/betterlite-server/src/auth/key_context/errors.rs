use std::collections::BTreeMap;

use betterlite_auth::auth_context_sources::context::context_failure;
use betterlite_auth::auth_end_users::check::EndUserBudgetExceeded;
use betterlite_auth::auth_errors::conversion::budget_details_exception;
use betterlite_auth::key_context::model_access::ModelAccessError;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};

// B886's denial keeps its own 403 fields, and B749's routing error its own type, param and code.
pub fn model_exception(error: &ModelAccessError) -> ProxyException {
    match error {
        ModelAccessError::Names(failure) => context_failure(failure),
        ModelAccessError::Authorize(denied) => match denied.denial() {
            Some(denial) => denial.as_proxy_exception().clone(),
            None => internal_exception(&error.to_string()),
        },
        ModelAccessError::Probe(denial) => denial.0.as_ref().clone(),
        ModelAccessError::FallbackDepth(depth) => internal_exception(&depth.to_string()),
    }
}

// B757's budget_exceeded answer: null param and the rejection's own status
pub fn budget_exception(exceeded: &EndUserBudgetExceeded) -> ProxyException {
    budget_details_exception(&exceeded.details)
}

pub fn internal_exception(message: &str) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: message.to_owned(),
        error_type: "internal_error".to_owned(),
        param: None,
        code: ExceptionCode::Status(500_i64),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}
