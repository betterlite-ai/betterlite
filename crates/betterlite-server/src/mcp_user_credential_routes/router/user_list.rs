use std::collections::{BTreeMap, BTreeSet};

use axum::extract::State;
use axum::{Extension, Json};
use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, user_api_key_has_admin_view};
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_db::mcp_user_credentials::types::CredentialType;
use betterlite_mcp::registry::lookup::ServerLookups as _;
use betterlite_mcp::registry::resolution::ServerAccessCheck;
use betterlite_mcp::registry::table::ServerTables as _;

use crate::auth::auth_identity::AuthContext;
use crate::mcp::management_server_access::AccessibleServerSources;
use crate::mcp_user_credential_routes::UserCredentialRoutesState;
use crate::mcp_user_credential_routes::error::{RouteError, UserCredentialRouteError};
use crate::mcp_user_credential_routes::types::MCPUserCredentialListItem;

use super::{LIST_USER_CREDENTIALS, caller_user_id, ensure_database};

pub(super) async fn list_user_credentials<Access, Sources>(
    State(state): State<UserCredentialRoutesState<Access, Sources>>,
    caller: Option<Extension<AuthContext>>,
) -> Result<Json<Vec<MCPUserCredentialListItem>>, RouteError<Access, Sources>>
where
    Access: ServerAccessCheck + 'static,
    Sources: AccessibleServerSources + 'static,
{
    let routes = &state;
    state
        .manage(caller, LIST_USER_CREDENTIALS, move |auth| async move {
            user_credentials(routes, &auth).await
        })
        .await
        .map(Json)
}

// LiteLLM's list_mcp_user_credentials: the caller's OAuth rows, names only where the caller may see the server
async fn user_credentials<Access, Sources>(
    state: &UserCredentialRoutesState<Access, Sources>,
    auth: &UserAPIKeyAuth,
) -> Result<Vec<MCPUserCredentialListItem>, RouteError<Access, Sources>>
where
    Access: ServerAccessCheck,
    Sources: AccessibleServerSources,
{
    ensure_database(state)?;
    let user_id = caller_user_id(auth).map_err(UserCredentialRouteError::Refusal)?;
    let credentials = state.store.list_user_oauth(&user_id).await?;
    if credentials.is_empty() {
        return Ok(Vec::new());
    }
    let server_ids: Vec<String> = credentials
        .iter()
        .filter_map(|credential| credential.server_id.clone())
        .collect();
    let rows = state.servers.get_mcp_servers(&server_ids).await?;
    let by_id = BTreeMap::from_iter(rows.into_iter().map(|row| (row.server_id.clone(), row)));
    let allowed = allowed_server_ids(state, auth).await?;
    let mut items = Vec::with_capacity(credentials.len());
    for credential in &credentials {
        let Some(server_id) = credential.server_id.as_deref() else {
            continue;
        };
        let names = visible_names(state, &by_id, allowed.as_ref(), server_id).await;
        let (server_name, alias) = names.unwrap_or_default();
        items.push(MCPUserCredentialListItem {
            server_id: server_id.to_owned(),
            server_name,
            alias,
            credential_type: CredentialType::Oauth2,
            has_credential: true,
            expires_at: credential.expires_at.clone(),
            connected_at: credential.connected_at.clone(),
        });
    }
    Ok(items)
}

// LiteLLM's allowed_server_ids: an admin view sees everything, everyone else the union over the contexts
async fn allowed_server_ids<Access, Sources>(
    state: &UserCredentialRoutesState<Access, Sources>,
    auth: &UserAPIKeyAuth,
) -> Result<Option<BTreeSet<String>>, RouteError<Access, Sources>>
where
    Access: ServerAccessCheck,
    Sources: AccessibleServerSources,
{
    if user_api_key_has_admin_view(auth) {
        return Ok(None);
    }
    let mut union = BTreeSet::new();
    let contexts = state
        .sources
        .effective_auth_contexts(auth)
        .await
        .map_err(UserCredentialRouteError::Sources)?;
    for context in contexts {
        let tables = state
            .sources
            .allowed_server_tables(&context)
            .await
            .map_err(UserCredentialRouteError::Sources)?;
        union.extend(tables.into_iter().map(|table| table.server_id));
    }
    Ok(Some(union))
}

// resolve_mcp_server in lock-free phases: the batch row, else the registry record read only for the lookup
async fn visible_names<Access, Sources>(
    state: &UserCredentialRoutesState<Access, Sources>,
    rows: &BTreeMap<String, McpServerTable>,
    allowed: Option<&BTreeSet<String>>,
    server_id: &str,
) -> Option<(Option<String>, Option<String>)>
where
    Access: ServerAccessCheck,
    Sources: AccessibleServerSources,
{
    let table = match rows.get(server_id) {
        Some(row) => row.clone(),
        None => {
            let registry = state.registry.read().await;
            let server = registry.server_by_id(server_id, None)?;
            registry.server_table(server)
        }
    };
    let visible = allowed.is_none_or(|ids| ids.contains(&table.server_id));
    visible.then(|| (table.server_name, table.alias))
}
