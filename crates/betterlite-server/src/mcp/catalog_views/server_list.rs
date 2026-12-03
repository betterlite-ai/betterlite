use std::collections::BTreeSet;
use std::error::Error as StdError;
use std::sync::Arc;

use axum::extract::{RawQuery, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::{Extension, Json};
use betterlite_auth::request_quota_view::RequestQuotaViewExt as _;
use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, user_api_key_has_admin_view};
use betterlite_auth::ui_session_identity::is_ui_session_credential;
use betterlite_config::sections::mcp_management_mode::ManagementMode;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_mcp::registry::lookup::ServerLookups as _;
use betterlite_mcp::registry::public_list::PublicMcpServers as _;
use betterlite_mcp::registry::resolution::ServerAccessCheck;
use betterlite_mcp::registry::table::ServerTables as _;

use super::refusal::HttpRefusal;
use super::{CatalogError, CatalogRouteError, CatalogViews};
use crate::auth::auth_identity::AuthContext;
use crate::management_effects::wrapper::default_management_auth;
use crate::mcp::management_server_access::{
    AccessibleServerSources,
    is_restricted_virtual_key_request as restricted_key_request, // ast-grep-ignore: no-long-names - LiteLLM's predicate name, the name the task sets
};
use crate::mcp::management_visibility::{
    redact_mcp_credentials_list,
    sanitize_mcp_server_list_for_non_admin as sanitize_non_admin_list, // ast-grep-ignore: no-long-names - LiteLLM's sanitizer name, kept for the MCP management routes
    sanitize_mcp_server_list_for_virtual_key as sanitize_virtual_key_list, // ast-grep-ignore: no-long-names - LiteLLM's sanitizer name, kept for the MCP management routes
    user_is_full_admin,
};
use crate::model_query::read_query;

mod tests;

const RESTRICTED_TEAM_DETAIL: &str =
    "Restricted virtual keys cannot query team-scoped MCP servers.";
const NON_MEMBER_DETAIL: &str = "You do not have permission to view MCP servers for this team.";

fn refusal(detail: &str) -> HttpRefusal {
    HttpRefusal::Text {
        status: StatusCode::FORBIDDEN,
        detail: detail.to_owned(),
    }
}

async fn team_rows<Access, Sources, ToolsFailure, HealthFailure>(
    views: &CatalogViews<Access, Sources, ToolsFailure, HealthFailure>,
    auth: &UserAPIKeyAuth,
    team_id: &str,
    restricted: bool,
) -> Result<Vec<McpServerTable>, CatalogRouteError<Access, Sources, ToolsFailure>>
where
    Access: ServerAccessCheck,
    Sources: AccessibleServerSources,
    ToolsFailure: StdError + Send + Sync + 'static,
    HealthFailure: StdError + Send + Sync + 'static,
{
    if restricted {
        return Err(CatalogError::Refusal(refusal(RESTRICTED_TEAM_DETAIL)));
    }
    if !user_api_key_has_admin_view(auth) {
        let team = views.teams.team(team_id).await?;
        let caller_user = auth.request_quota_view().user_id;
        let is_member = team
            .team
            .fields
            .base
            .members_with_roles
            .iter()
            .any(|member| {
                member
                    .base
                    .user_id
                    .as_deref()
                    .is_some_and(|user_id| Some(user_id) == caller_user)
            });
        if !is_member {
            return Err(CatalogError::Refusal(refusal(NON_MEMBER_DETAIL)));
        }
    }
    let team = views.teams.team(team_id).await?;
    let mut ids = views.teams.allowed_server_ids(&team).await?;
    let registry = views.registry.read().await;
    ids.extend(registry.get_allow_all_keys_server_ids());
    let mut rows = Vec::new();
    for server_id in &ids {
        let Some(server) = registry.server_by_id(server_id, None) else {
            continue;
        };
        rows.push(registry.server_table(server));
    }
    let public_ids = registry.public_mcp_servers();
    let redacted = redact_mcp_credentials_list(&rows, &registry, public_ids);
    drop(registry);
    redacted.map_err(CatalogError::Redaction)
}

async fn accessible_rows<Access, Sources, ToolsFailure, HealthFailure>(
    views: &CatalogViews<Access, Sources, ToolsFailure, HealthFailure>,
    auth: &UserAPIKeyAuth,
) -> Result<Vec<McpServerTable>, CatalogRouteError<Access, Sources, ToolsFailure>>
where
    Access: ServerAccessCheck,
    Sources: AccessibleServerSources,
    ToolsFailure: StdError + Send + Sync + 'static,
    HealthFailure: StdError + Send + Sync + 'static,
{
    let rows = if views.mode == ManagementMode::ViewAll && !restricted_key_request(auth) {
        views.registry.read().await.all_server_tables()
    } else {
        let mut seen = BTreeSet::new();
        let mut rows = Vec::new();
        for context in views
            .sources
            .effective_auth_contexts(auth)
            .await
            .map_err(CatalogError::Sources)?
        {
            let tables = views
                .sources
                .allowed_server_tables(&context)
                .await
                .map_err(CatalogError::Sources)?;
            rows.extend(
                tables
                    .into_iter()
                    .filter(|table| seen.insert(table.server_id.clone())),
            );
        }
        rows
    };
    let registry = views.registry.read().await;
    let public_ids = registry.public_mcp_servers();
    let redacted = redact_mcp_credentials_list(&rows, &registry, public_ids);
    drop(registry);
    redacted.map_err(CatalogError::Redaction)
}

// The annotations are set before the sanitizers run; B4717 decides which of them survive
async fn annotate_credentials<Access, Sources, ToolsFailure, HealthFailure>(
    views: &CatalogViews<Access, Sources, ToolsFailure, HealthFailure>,
    auth: &UserAPIKeyAuth,
    rows: &mut [McpServerTable],
) -> Result<(), CatalogRouteError<Access, Sources, ToolsFailure>>
where
    Access: ServerAccessCheck,
    Sources: AccessibleServerSources,
    ToolsFailure: StdError + Send + Sync + 'static,
    HealthFailure: StdError + Send + Sync + 'static,
{
    let user_id = auth.request_quota_view().user_id.unwrap_or_default();
    if user_id.is_empty() {
        return Ok(());
    }
    let Some(database) = views.database.as_ref() else {
        return Ok(());
    };
    let byok_ids: Vec<String> = rows
        .iter()
        .filter(|row| row.is_byok.0)
        .map(|row| row.server_id.clone())
        .collect();
    if byok_ids.is_empty() {
        return Ok(());
    }
    let with_credentials = database.credential_server_ids(user_id, &byok_ids).await?;
    for server in rows {
        if server.is_byok.0 {
            server.has_user_credential = Some(with_credentials.contains(&server.server_id));
        }
    }
    Ok(())
}

async fn reveal_rows<Access, Sources, ToolsFailure, HealthFailure>(
    views: &CatalogViews<Access, Sources, ToolsFailure, HealthFailure>,
    auth: &UserAPIKeyAuth,
    rows: Vec<McpServerTable>,
    restricted: bool,
) -> Result<Vec<McpServerTable>, CatalogRouteError<Access, Sources, ToolsFailure>>
where
    Access: ServerAccessCheck,
    Sources: AccessibleServerSources,
    ToolsFailure: StdError + Send + Sync + 'static,
    HealthFailure: StdError + Send + Sync + 'static,
{
    let registry = views.registry.read().await;
    let public_ids = registry.public_mcp_servers();
    let visible = if restricted {
        sanitize_virtual_key_list(&rows, &registry, public_ids)
    } else if !user_is_full_admin(auth) {
        sanitize_non_admin_list(&rows, &registry, public_ids)
    } else {
        Ok(rows)
    };
    drop(registry);
    visible.map_err(CatalogError::Redaction)
}

pub(crate) async fn list_servers<Access, Sources, ToolsFailure, HealthFailure>(
    State(views): State<Arc<CatalogViews<Access, Sources, ToolsFailure, HealthFailure>>>,
    caller: Option<Extension<AuthContext>>,
    RawQuery(raw_query): RawQuery,
) -> Result<Response, CatalogRouteError<Access, Sources, ToolsFailure>>
where
    Access: ServerAccessCheck + 'static,
    Sources: AccessibleServerSources + 'static,
    ToolsFailure: StdError + Send + Sync + 'static,
    HealthFailure: StdError + Send + Sync + 'static,
{
    let source_key = caller.and_then(|extension| extension.0.principal.source_key.0);
    let auth = default_management_auth(source_key.as_ref())?;
    let (values, [connected_app_view]) =
        match read_query(raw_query.as_deref(), ["connected_app_view"]) {
            Ok(parsed) => parsed,
            Err(error) => return Ok(error.into_response()),
        };
    let restricted = restricted_key_request(&auth);
    let requested_team = values.get("team_id").map(|text| text.trim().to_owned());
    let team_branch = requested_team.as_deref().filter(|id| !id.is_empty());
    let mut rows = match team_branch {
        Some(team) => team_rows(&views, &auth, team, restricted).await?,
        None => accessible_rows(&views, &auth).await?,
    };
    rows.sort_by_cached_key(|row| {
        let named = [&row.server_name, &row.alias]
            .into_iter()
            .find_map(|candidate| candidate.as_deref().filter(|text| !text.is_empty()));
        (
            named.unwrap_or(row.server_id.as_str()).to_lowercase(),
            row.server_id.clone(),
        )
    });
    if connected_app_view && is_ui_session_credential(&auth) {
        let reachable = views.connections.reachable_server_ids(&auth).await?;
        for row in &mut rows {
            row.connected_app_reachable = Some(reachable.contains(&row.server_id));
        }
    }
    annotate_credentials(&views, &auth, &mut rows).await?;
    let visible = reveal_rows(&views, &auth, rows, restricted).await?;
    Ok(Json(visible).into_response())
}
