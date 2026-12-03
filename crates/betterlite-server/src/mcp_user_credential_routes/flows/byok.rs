use axum::http::StatusCode;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::registry::resolution::ServerAccessCheck;

use super::super::UserCredentialRoutesState;
use super::super::error::{BYOK_NOT_SUPPORTED, HttpRefusal, RouteError, UserCredentialRouteError};
use super::super::ports::CredentialServerSources;
use super::super::types::{MCPUserCredentialRequest, MCPUserCredentialResponse};
use super::{authorized_server, caller_user_id, credential_target, ensure_database};

// LiteLLM's store_mcp_user_credential: database, authorization, the BYOK flag, the user id, then the write
pub(crate) async fn store_byok<Access, Sources>(
    state: &UserCredentialRoutesState<Access, Sources>,
    auth: &UserAPIKeyAuth,
    server_id: &str,
    request: &MCPUserCredentialRequest,
) -> Result<MCPUserCredentialResponse, RouteError<Access, Sources>>
where
    Access: ServerAccessCheck,
    Sources: CredentialServerSources,
{
    ensure_database(state).await?;
    let server = authorized_server(state, auth, server_id).await?;
    if !server.is_byok.0 {
        return Err(UserCredentialRouteError::Refusal(HttpRefusal::new(
            StatusCode::BAD_REQUEST,
            BYOK_NOT_SUPPORTED,
        )));
    }
    let user_id = caller_user_id(auth)?;
    if !request.save {
        return Ok(MCPUserCredentialResponse {
            server_id: server_id.to_owned(),
            has_credential: false,
        });
    }
    state
        .store
        .store_byok(&user_id, server_id, &request.credential)
        .await?;
    state.byok.invalidate(&user_id, server_id).await;
    Ok(MCPUserCredentialResponse {
        server_id: server_id.to_owned(),
        has_credential: true,
    })
}

// LiteLLM's delete_mcp_user_credential: database, the target user, the delete whatever the row holds
pub(crate) async fn delete_byok<Access, Sources>(
    state: &UserCredentialRoutesState<Access, Sources>,
    auth: &UserAPIKeyAuth,
    server_id: &str,
    requested: Option<&str>,
) -> Result<MCPUserCredentialResponse, RouteError<Access, Sources>>
where
    Access: ServerAccessCheck,
    Sources: CredentialServerSources,
{
    ensure_database(state).await?;
    let target = credential_target(auth, requested)?;
    state.store.delete(&target, server_id).await?;
    state.byok.invalidate(&target, server_id).await;
    Ok(MCPUserCredentialResponse {
        server_id: server_id.to_owned(),
        has_credential: false,
    })
}
