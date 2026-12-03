use std::collections::{BTreeMap, BTreeSet};
use std::future::ready;

use axum::http::StatusCode;
use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, user_api_key_has_admin_view};
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_db::mcp_user_credentials::types::{
    CredentialType, McpUserCredentialListItem as StoredItem, OAuthCredentialPayload,
};
use betterlite_mcp::registry::resolution::{
    DbLookup, LookupFuture, ResolveError, ResolveTarget, ServerAccessCheck, resolve_server,
};
use betterlite_mcp::registry::servers::ServerRegistry;

use super::super::UserCredentialRoutesState;
use super::super::error::{ADMIN_LIST_REQUIRED, HttpRefusal, RouteError, UserCredentialRouteError};
use super::super::ports::CredentialServerSources;
use super::super::types::MCPUserCredentialListItem;
use super::{caller_user_id, ensure_database};

// LiteLLM's list_mcp_user_credentials: the caller's OAuth rows, names only where the caller may see the server
pub(crate) async fn user_credentials<Access, Sources>(
    state: &UserCredentialRoutesState<Access, Sources>,
    auth: &UserAPIKeyAuth,
) -> Result<Vec<MCPUserCredentialListItem>, RouteError<Access, Sources>>
where
    Access: ServerAccessCheck,
    Sources: CredentialServerSources,
{
    ensure_database(state).await?;
    let user_id = caller_user_id(auth)?;
    let credentials = state.store.list_user_oauth(&user_id).await?;
    if credentials.is_empty() {
        return Ok(Vec::new());
    }
    collect_items(state, auth, &credentials).await
}

async fn collect_items<Access, Sources>(
    state: &UserCredentialRoutesState<Access, Sources>,
    auth: &UserAPIKeyAuth,
    credentials: &[OAuthCredentialPayload],
) -> Result<Vec<MCPUserCredentialListItem>, RouteError<Access, Sources>>
where
    Access: ServerAccessCheck,
    Sources: CredentialServerSources,
{
    let server_ids = named_server_ids(credentials);
    if server_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = state.servers.get_mcp_servers(&server_ids).await?;
    let by_id: BTreeMap<String, McpServerTable> = rows
        .into_iter()
        .map(|row| (row.server_id.clone(), row))
        .collect();
    let allowed = allowed_ids(state, auth).await?;
    let lookup = BatchLookup { rows: &by_id };
    let registry = state.registry.read().await;
    let mut items = Vec::with_capacity(credentials.len());
    for credential in credentials {
        let Some(server_id) = credential.server_id.as_deref() else {
            continue;
        };
        let names = resolved_names(&registry, &lookup, allowed.as_ref(), server_id)
            .await
            .map_err(UserCredentialRouteError::Lookup)?;
        items.push(item_for(server_id, names, credential));
    }
    Ok(items)
}

fn named_server_ids(credentials: &[OAuthCredentialPayload]) -> Vec<String> {
    credentials
        .iter()
        .filter_map(|credential| credential.server_id.clone())
        .collect()
}

// LiteLLM's allowed_server_ids: an admin view sees everything, everyone else the union over the contexts
async fn allowed_ids<Access, Sources>(
    state: &UserCredentialRoutesState<Access, Sources>,
    auth: &UserAPIKeyAuth,
) -> Result<Option<BTreeSet<String>>, RouteError<Access, Sources>>
where
    Access: ServerAccessCheck,
    Sources: CredentialServerSources,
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
        let ids = state
            .sources
            .allowed_server_ids(&context)
            .await
            .map_err(UserCredentialRouteError::Sources)?;
        union.extend(ids);
    }
    Ok(Some(union))
}

// resolve_mcp_server with the batch rows as its db_lookup: the table's own id decides visibility
async fn resolved_names(
    registry: &ServerRegistry,
    lookup: &dyn DbLookup,
    allowed: Option<&BTreeSet<String>>,
    server_id: &str,
) -> Result<Option<(Option<String>, Option<String>)>, ResolveError> {
    let target = ResolveTarget {
        server_id,
        id_client_ip: None,
        name_client_ip: None,
        match_name: false,
    };
    let Some(server) = resolve_server(registry, target, None, Some(lookup)).await? else {
        return Ok(None);
    };
    let visible = allowed.is_none_or(|ids| ids.contains(&server.table.server_id));
    Ok(visible.then(|| (server.table.server_name, server.table.alias)))
}

fn item_for(
    server_id: &str,
    names: Option<(Option<String>, Option<String>)>,
    credential: &OAuthCredentialPayload,
) -> MCPUserCredentialListItem {
    let (server_name, alias) = names.unwrap_or_default();
    MCPUserCredentialListItem {
        server_id: server_id.to_owned(),
        server_name,
        alias,
        credential_type: CredentialType::Oauth2,
        has_credential: true,
        expires_at: credential.expires_at.clone(),
        connected_at: credential.connected_at.clone(),
    }
}

// LiteLLM passes its prefetched dict as db_lookup, so the batch read is the only server query
struct BatchLookup<'rows> {
    rows: &'rows BTreeMap<String, McpServerTable>,
}

impl DbLookup for BatchLookup<'_> {
    fn db_table<'lookup>(
        &'lookup self,
        server_id: &'lookup str,
    ) -> LookupFuture<'lookup, Option<McpServerTable>> {
        Box::pin(ready(Ok(self.rows.get(server_id).cloned())))
    }
}

// LiteLLM's list_mcp_server_user_credentials: the role gate comes before the database check
pub(crate) async fn server_credentials<Access, Sources>(
    state: &UserCredentialRoutesState<Access, Sources>,
    auth: &UserAPIKeyAuth,
    server_id: &str,
) -> Result<Vec<StoredItem>, RouteError<Access, Sources>>
where
    Access: ServerAccessCheck,
    Sources: CredentialServerSources,
{
    if !user_api_key_has_admin_view(auth) {
        return Err(UserCredentialRouteError::Refusal(HttpRefusal::new(
            StatusCode::FORBIDDEN,
            ADMIN_LIST_REQUIRED,
        )));
    }
    ensure_database(state).await?;
    let rows = state.store.list_server_credentials(server_id).await?;
    Ok(rows)
}
