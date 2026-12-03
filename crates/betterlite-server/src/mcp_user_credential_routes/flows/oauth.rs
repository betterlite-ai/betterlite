use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::mcp_user_credentials::types::StoreOAuthCredential;
use betterlite_mcp::registry::lookup::ServerLookups as _;
use betterlite_mcp::registry::resolution::ServerAccessCheck;
use betterlite_mcp::server_record::binding::BindingMode;
use chrono::Utc;

use super::super::UserCredentialRoutesState;
use super::super::error::{HttpRefusal, RouteError, UserCredentialRouteError};
use super::super::ports::CredentialServerSources;
use super::super::status::expires_before_now;
use super::super::types::{MCPOAuthUserCredentialRequest, MCPOAuthUserCredentialStatus};
use super::{authorized_server, caller_user_id, credential_target, ensure_database};

// LiteLLM's store_mcp_oauth_user_credential: the binding gate runs on the registry record, before the user id
pub(crate) async fn store_oauth<Access, Sources>(
    state: &UserCredentialRoutesState<Access, Sources>,
    auth: &UserAPIKeyAuth,
    server_id: &str,
    request: &MCPOAuthUserCredentialRequest,
) -> Result<MCPOAuthUserCredentialStatus, RouteError<Access, Sources>>
where
    Access: ServerAccessCheck,
    Sources: CredentialServerSources,
{
    ensure_database(state).await?;
    let _server = authorized_server(state, auth, server_id).await?;
    if binding_enforced(state, server_id).await {
        return Err(UserCredentialRouteError::Refusal(
            HttpRefusal::binding_enforced(server_id),
        ));
    }
    let user_id = caller_user_id(auth)?;
    let stored = StoreOAuthCredential {
        user_id: &user_id,
        server_id,
        access_token: &request.access_token,
        refresh_token: request.refresh_token.as_ref(),
        expires_in: request.expires_in,
        scopes: request.scopes.as_deref(),
        skip_byok_guard: false,
        identity_binding_proof: None,
    };
    state.store.store_oauth(&stored).await?;
    state.tokens.invalidate(&user_id, server_id).await;
    let read_back = state.store.get_oauth(&user_id, server_id).await?;
    let expires_at = read_back.and_then(|payload| payload.expires_at);
    Ok(MCPOAuthUserCredentialStatus {
        server_id: server_id.to_owned(),
        has_credential: true,
        expires_at,
        is_expired: false,
        connected_at: None,
    })
}

// LiteLLM's delete_mcp_oauth_user_credential: only a row that reads back as OAuth2 is deleted
pub(crate) async fn delete_oauth<Access, Sources>(
    state: &UserCredentialRoutesState<Access, Sources>,
    auth: &UserAPIKeyAuth,
    server_id: &str,
    requested: Option<&str>,
) -> Result<MCPOAuthUserCredentialStatus, RouteError<Access, Sources>>
where
    Access: ServerAccessCheck,
    Sources: CredentialServerSources,
{
    ensure_database(state).await?;
    let target = credential_target(auth, requested)?;
    if state.store.get_oauth(&target, server_id).await?.is_some() {
        state.store.delete(&target, server_id).await?;
        state.tokens.invalidate(&target, server_id).await;
    }
    Ok(disconnected(server_id))
}

fn disconnected(server_id: &str) -> MCPOAuthUserCredentialStatus {
    MCPOAuthUserCredentialStatus {
        server_id: server_id.to_owned(),
        has_credential: false,
        expires_at: None,
        is_expired: false,
        connected_at: None,
    }
}

// LiteLLM's get_mcp_oauth_user_credential_status: the caller's row, with its own inline expiry comparison
pub(crate) async fn oauth_status<Access, Sources>(
    state: &UserCredentialRoutesState<Access, Sources>,
    auth: &UserAPIKeyAuth,
    server_id: &str,
) -> Result<MCPOAuthUserCredentialStatus, RouteError<Access, Sources>>
where
    Access: ServerAccessCheck,
    Sources: CredentialServerSources,
{
    ensure_database(state).await?;
    let user_id = caller_user_id(auth)?;
    let Some(credential) = state.store.get_oauth(&user_id, server_id).await? else {
        return Ok(disconnected(server_id));
    };
    let now = state.clock.now().with_timezone(&Utc);
    let is_expired = expires_before_now(credential.expires_at.as_deref(), now);
    Ok(MCPOAuthUserCredentialStatus {
        server_id: server_id.to_owned(),
        has_credential: true,
        expires_at: credential.expires_at,
        is_expired,
        connected_at: credential.connected_at,
    })
}

// LiteLLM reads oauth_identity_binding off the manager's registry record, never off the database row
async fn binding_enforced<Access, Sources>(
    state: &UserCredentialRoutesState<Access, Sources>,
    server_id: &str,
) -> bool
where
    Access: ServerAccessCheck,
    Sources: CredentialServerSources,
{
    let registry = state.registry.read().await;
    let binding = registry
        .server_by_id(server_id, None)
        .and_then(|server| server.fields.oauth_identity_binding.as_ref());
    binding.is_some_and(|binding| binding.mode == BindingMode::Enforce)
}
