pub(crate) mod byok;
pub(crate) mod lists;
pub(crate) mod oauth;

use axum::http::StatusCode;
use betterlite_auth::auth_key_lookup::key_identity;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_mcp::registry::resolution::ServerAccessCheck;

use crate::mcp::management_access::get_prisma_client_or_throw;
use crate::mcp::management_server_access::{ManagementAccessError, authorize_and_fetch_mcp_server};
use crate::mcp::management_visibility::resolve_credential_target_user_id;

use super::UserCredentialRoutesState;
use super::error::{DATABASE_NOT_CONNECTED, HttpRefusal, RouteError, UserCredentialRouteError};
use super::ports::CredentialServerSources;

pub(super) fn caller_user_id(auth: &UserAPIKeyAuth) -> Result<String, HttpRefusal> {
    key_identity(auth)
        .user_id
        .filter(|user_id| !user_id.is_empty())
        .ok_or_else(HttpRefusal::missing_user_id)
}

pub(super) fn credential_target(
    auth: &UserAPIKeyAuth,
    requested: Option<&str>,
) -> Result<String, HttpRefusal> {
    // ast-grep-ignore: no-long-names - B4717 names the guard and its definition carries the same ignore
    let resolved = resolve_credential_target_user_id(auth, requested);
    resolved.map_err(HttpRefusal::from_target)
}

// LiteLLM's get_prisma_client_or_throw: the handle is only checked for presence, the store owns the reads
pub(super) async fn ensure_database<Access, Sources>(
    state: &UserCredentialRoutesState<Access, Sources>,
) -> Result<(), RouteError<Access, Sources>>
where
    Access: ServerAccessCheck,
    Sources: CredentialServerSources,
{
    let _database = get_prisma_client_or_throw(state.database.as_deref(), DATABASE_NOT_CONNECTED)
        .map_err(|error| HttpRefusal::from_database(&error))?;
    Ok(())
}

// B10135's _authorize_and_fetch_mcp_server: the database row, then the registry, then the access check
pub(super) async fn authorized_server<Access, Sources>(
    state: &UserCredentialRoutesState<Access, Sources>,
    auth: &UserAPIKeyAuth,
    server_id: &str,
) -> Result<McpServerTable, RouteError<Access, Sources>>
where
    Access: ServerAccessCheck,
    Sources: CredentialServerSources,
{
    let registry = state.registry.read().await;
    let resolved = authorize_and_fetch_mcp_server(
        &registry,
        state.db_lookup.as_ref(),
        state.access.as_ref(),
        auth,
        server_id,
    )
    .await;
    drop(registry);
    match resolved {
        Ok(server) => Ok(server),
        Err(ManagementAccessError::NotFound(detail)) => Err(UserCredentialRouteError::Refusal(
            HttpRefusal::from_detail(StatusCode::NOT_FOUND, detail),
        )),
        Err(ManagementAccessError::Forbidden(detail)) => Err(UserCredentialRouteError::Refusal(
            HttpRefusal::from_detail(StatusCode::FORBIDDEN, detail),
        )),
        Err(ManagementAccessError::Lookup(source)) => Err(UserCredentialRouteError::Lookup(source)),
        Err(ManagementAccessError::Access(source)) => Err(UserCredentialRouteError::Access(source)),
    }
}
