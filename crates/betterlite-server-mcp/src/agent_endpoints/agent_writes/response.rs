use std::slice::from_ref;

use axum::Json;
use axum::response::{IntoResponse as _, Response};
use betterlite_core::agents::AgentResponse;
use betterlite_redact::structured::SensitiveDataMasker;

use super::error::AgentWriteError;
use super::error::write_failure;
use crate::agent_credentials::response::JwtAgentSettings;
use crate::agent_credentials::response::redact_sensitive_agent_fields;

// redact_sensitive_agent_fields((result,), is_admin=True)[0]: the admin's answer without secrets.
pub(crate) fn redacted_answer(
    result: &AgentResponse,
    jwt: JwtAgentSettings,
    masker: &SensitiveDataMasker,
    log_prefix: &str,
) -> Response {
    match redact_sensitive_agent_fields(from_ref(result), true, jwt, masker) {
        Ok(values) => values.into_iter().next().map_or_else(
            || write_failure(AgentWriteError::EmptyRedaction, log_prefix),
            |value| Json(value).into_response(),
        ),
        Err(error) => write_failure(AgentWriteError::Redact(error), log_prefix),
    }
}
