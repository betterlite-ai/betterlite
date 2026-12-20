use axum::extract::{Path, State};
use axum::{Extension, Json};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::registry::resolution::ServerAccessCheck;
use chrono::{DateTime, Utc};

use crate::mcp::management_server_access::AccessibleServerSources;
use crate::mcp_user_credential_routes::UserCredentialRoutesState;
use crate::mcp_user_credential_routes::error::{RouteError, UserCredentialRouteError};
use crate::mcp_user_credential_routes::types::MCPOAuthUserCredentialStatus;
use betterlite_server_base::auth_context::AuthContext;

use super::{OAUTH_STATUS, caller_user_id, ensure_database};

pub(super) async fn oauth_credential_status<Access, Sources>(
    State(state): State<UserCredentialRoutesState<Access, Sources>>,
    Path(server_id): Path<String>,
    caller: Option<Extension<AuthContext>>,
) -> Result<Json<MCPOAuthUserCredentialStatus>, RouteError<Access, Sources>>
where
    Access: ServerAccessCheck + 'static,
    Sources: AccessibleServerSources + 'static,
{
    let routes = &state;
    state
        .manage(caller, OAUTH_STATUS, move |auth| async move {
            oauth_status(routes, &auth, &server_id).await
        })
        .await
        .map(Json)
}

// LiteLLM's get_mcp_oauth_user_credential_status: the caller's row, with its own inline expiry comparison
async fn oauth_status<Access, Sources>(
    state: &UserCredentialRoutesState<Access, Sources>,
    auth: &UserAPIKeyAuth,
    server_id: &str,
) -> Result<MCPOAuthUserCredentialStatus, RouteError<Access, Sources>>
where
    Access: ServerAccessCheck,
    Sources: AccessibleServerSources,
{
    ensure_database(state)?;
    let user_id = caller_user_id(auth).map_err(UserCredentialRouteError::Refusal)?;
    let Some(credential) = state.store.get_oauth(&user_id, server_id).await? else {
        return Ok(MCPOAuthUserCredentialStatus {
            server_id: server_id.to_owned(),
            has_credential: false,
            expires_at: None,
            is_expired: false,
            connected_at: None,
        });
    };
    let now = state.clock.now().with_timezone(&Utc);
    // LiteLLM's inline fromisoformat check: a value Python cannot parse, or a naive one, reads as live
    let is_expired = credential.expires_at.as_deref().is_some_and(|text| {
        DateTime::parse_from_rfc3339(text).is_ok_and(|expires| expires.to_utc() < now)
    });
    Ok(MCPOAuthUserCredentialStatus {
        server_id: server_id.to_owned(),
        has_credential: true,
        expires_at: credential.expires_at,
        is_expired,
        connected_at: credential.connected_at,
    })
}
