use std::collections::BTreeMap;

use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};

use crate::auth_pricing::unpriced::unpriced_models_block_message;
use crate::entity_model_access::error::EntityModelAccessError;

pub const TRACE_ID_MESSAGE: &str =
    "Requests made with this agent's key must include the x-litellm-trace-id header.";
pub const NO_MODEL_GRANTS_MESSAGE: &str = "This agent has no model grants";

// block_requests_for_models_without_pricing: the singular/plural text, 403 model_cost_map_missing, param model
#[must_use]
pub fn unpriced_exception(models: &[String]) -> ProxyException {
    proxy_exception(
        unpriced_models_block_message(models),
        ProxyErrorTypes::ModelCostMapMissing.to_string(),
        Some("model".to_owned()),
        403,
    )
}

// the agent key without a trace id is a bad request with a null param
#[must_use]
pub fn trace_id_exception() -> ProxyException {
    proxy_exception(
        TRACE_ID_MESSAGE.to_owned(),
        ProxyErrorTypes::BadRequestError.to_string(),
        None,
        400,
    )
}

// HTTPException(403, ...) renders as auth_error with the param getattr falls back to
#[must_use]
pub fn no_model_grants_exception() -> ProxyException {
    proxy_exception(
        NO_MODEL_GRANTS_MESSAGE.to_owned(),
        ProxyErrorTypes::AuthError.to_string(),
        Some("None".to_owned()),
        403,
    )
}

// the blocked-team exception names the admin route that lifts the block
#[must_use]
pub fn blocked_team_message(team_id: &str) -> String {
    format!("Team={team_id} is blocked. Update via `/team/unblock` if you're an admin.")
}

// only a team_model_access_denied ProxyException may be rescued by the key's access groups; the typed denial carries it
#[must_use]
pub fn team_model_denial(error: &EntityModelAccessError) -> Option<ProxyException> {
    let EntityModelAccessError::Denied(denial) = error else {
        return None;
    };
    let exception = denial.as_proxy_exception();
    (exception.error_type == ProxyErrorTypes::TeamModelAccessDenied.to_string())
        .then(|| exception.clone())
}

#[must_use]
pub fn proxy_exception(
    message: String,
    error_type: String,
    param: Option<String>,
    status_code: i64,
) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message,
        error_type,
        param,
        code: ExceptionCode::Status(status_code),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}
