use axum::extract::{RawQuery, State};
use axum::{Extension, Json};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_core::api::managed_resource_store::is_proxy_admin;

use betterlite_server_base::auth_context::AuthContext;

use super::error::RouteError;
use super::models::{SessionSelectors, SessionsTerminateResponse, decode_selectors};
use super::{RequestParentSpan, SessionState, TERMINATE_SESSIONS, manage};

pub(crate) mod get;

// DELETE /v1/mcp/sessions: FastAPI validates the query (422) before the endpoint gates (403, 400)
pub(crate) async fn delete_mcp_gateway_sessions(
    State(state): State<SessionState>,
    caller: Option<Extension<AuthContext>>,
    parent: Option<Extension<RequestParentSpan>>,
    RawQuery(raw_query): RawQuery,
) -> Result<Json<SessionsTerminateResponse>, RouteError> {
    let selectors =
        decode_selectors(raw_query.as_deref().unwrap_or_default()).map_err(|refusal| {
            RouteError::InvalidQuery {
                issues: refusal.issues,
            }
        })?;
    let principal = caller
        .as_ref()
        .map(|extension| extension.0.principal.clone());
    let parent_span = parent.as_ref().map(|extension| &extension.0.0);
    let span = state.span.clone();
    let terminated = manage(
        span,
        parent_span,
        caller,
        TERMINATE_SESSIONS,
        move |_auth| async move {
            terminate_sessions(&state, principal.as_ref(), &selectors).await
        },
    )
    .await?;
    Ok(Json(terminated))
}

// LiteLLM's _user_is_full_admin, then the selector check, then the terminate call
async fn terminate_sessions(
    state: &SessionState,
    principal: Option<&Principal>,
    selectors: &SessionSelectors,
) -> Result<SessionsTerminateResponse, RouteError> {
    if !is_proxy_admin(principal) {
        return Err(RouteError::TerminateForbidden);
    }
    if selectors.session_id_prefix.is_none() && selectors.user_id.is_none() {
        return Err(RouteError::NoSelectors);
    }
    Ok(state
        .terminate
        .terminate(
            selectors.session_id_prefix.as_deref(),
            selectors.user_id.as_deref(),
        )
        .await)
}
