use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_error::envelope::DetailBody;

use crate::agent_endpoints::identity_admin::error::{Detail, IdentityAdminError};
use crate::proxy_config_state::error::ConfigStateError;

use super::ports::PortFailure;

// LiteLLM wraps each route body in `except Exception as e: raise HTTPException(status_code=500, detail=str(e))`
pub(super) fn unexpected_failure(failure: PortFailure) -> IdentityAdminError {
    let PortFailure { source } = failure;
    IdentityAdminError {
        status: 500,
        detail: Detail::Text(source.to_string()),
    }
}

// make_public re-raises save_config's HTTPException, so a list the config file owns keeps its structured 400
pub(super) fn save_failure(failure: PortFailure) -> Response {
    if let Some(ConfigStateError::ConfigOwned(detail)) =
        failure.source.downcast_ref::<ConfigStateError>()
    {
        let body = DetailBody {
            detail: detail.as_ref(),
        };
        return (StatusCode::BAD_REQUEST, Json(body)).into_response();
    }
    unexpected_failure(failure).into_response()
}

// make_agent_public's 400 for an agent whose id the saved list already holds
pub(super) fn already_public(agent_name: &str) -> IdentityAdminError {
    let detail = format!("Agent with name {agent_name} already in public agent groups");
    IdentityAdminError {
        status: 400,
        detail: Detail::Text(detail),
    }
}

pub(super) fn missing_agent(agent_id: &str) -> IdentityAdminError {
    IdentityAdminError {
        status: 404,
        detail: Detail::Text(format!("Agent with ID {agent_id} not found")),
    }
}

pub(super) fn unexpected_role() -> IdentityAdminError {
    IdentityAdminError {
        status: 500,
        detail: Detail::Text(String::from("the caller's role could not be read")),
    }
}
