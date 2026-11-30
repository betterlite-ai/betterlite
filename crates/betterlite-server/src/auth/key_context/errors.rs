use std::collections::BTreeMap;

use betterlite_auth::auth_context_sources::context::context_failure;
use betterlite_auth::auth_errors::conversion::other_message_exception;
use betterlite_auth::auth_org_lookup::error::proxy_exception as org_lookup_exception;
use betterlite_auth::entity_model_access::error::EntityModelAccessError;
use betterlite_auth::key_context::model_access::ModelAccessError;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};

use crate::auth::team_budget_admission::team_budget_exception;

// B886's denial keeps its own 403 fields, and B749's routing error its own type, param and code.
#[must_use]
pub fn model_exception(error: &ModelAccessError) -> ProxyException {
    match error {
        ModelAccessError::Names(failure) => context_failure(failure),
        ModelAccessError::Authorize(authorize) => authorize_exception(authorize),
        ModelAccessError::Probe(denial) => denial.0.as_ref().clone(),
        ModelAccessError::FallbackDepth(depth) => internal_exception(&depth.to_string()),
    }
}

// _as_proxy_exception over the rest of what can_key_call_model raises, as B886's own stage answers them
fn authorize_exception(error: &EntityModelAccessError) -> ProxyException {
    match error {
        EntityModelAccessError::Denied(denial) => denial.as_proxy_exception().clone(),
        EntityModelAccessError::RecurseDepth { model } => other_message_exception(&format!(
            "Unable to parse model, max fallback depth exceeded - received model: {model}"
        )),
        EntityModelAccessError::Member(budget) => team_budget_exception(budget),
        EntityModelAccessError::Project(lookup) => org_lookup_exception(lookup),
        EntityModelAccessError::TeamRow(row) => other_message_exception(&row.to_string()),
    }
}

#[must_use]
pub fn internal_exception(message: &str) -> ProxyException {
    let init = ProxyExceptionInit {
        message: message.to_owned(),
        error_type: "internal_error".to_owned(),
        param: None,
        code: ExceptionCode::Status(500_i64),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    };
    ProxyException::new(init)
}
