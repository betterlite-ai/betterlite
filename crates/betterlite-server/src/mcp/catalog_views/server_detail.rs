use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::sync::Arc;

use axum::extract::{Path, RawQuery, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::{Extension, Json};
use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, user_api_key_has_admin_view};
use betterlite_config::sections::mcp_management_mode::ManagementMode;
use betterlite_db::managed_resource_rows::mcp::{McpServerTable, McpStatus};
use betterlite_db::managed_resource_rows::wire::RowTimestamp;
use betterlite_mcp::registry::lookup::ServerLookups as _;
use betterlite_mcp::registry::public_list::PublicMcpServers as _;
use betterlite_mcp::registry::resolution::{
    AuthorizeDetails, AuthorizeError, AuthorizeOptions, NonAdminMissing, ResolutionSource,
    ResolveError, ResolvedServer, ServerAccessCheck, authorize_server,
};
use betterlite_mcp::registry::servers::ServerRegistry;
use betterlite_mcp::registry::table::ServerTables as _;
use chrono::NaiveDateTime;

use super::refusal::HttpRefusal;
use super::{CatalogError, CatalogRouteError, CatalogViews, request_facts, response_status};
use crate::auth::auth_identity::AuthContext;
use crate::management_effects::wrapper::default_management_auth;
use crate::mcp::admin_credential_view::redact_mcp_credentials;
use crate::mcp::management_access::get_prisma_client_or_throw;
use crate::mcp::management_server_access::{
    AccessibleServerSources,
    is_restricted_virtual_key_request as restricted_key_request, // ast-grep-ignore: no-long-names - LiteLLM's predicate name, the name the task sets
};
use crate::mcp::management_visibility::{
    sanitize_mcp_server_for_non_admin as sanitize_non_admin, // ast-grep-ignore: no-long-names - LiteLLM's sanitizer name, kept for the MCP management routes
    sanitize_mcp_server_for_virtual_key as sanitize_virtual_key, // ast-grep-ignore: no-long-names - LiteLLM's sanitizer name, kept for the MCP management routes
    user_is_full_admin,
};
use crate::mcp_user_env_routes::error::DATABASE_NOT_CONNECTED;
use crate::model_query::read_query;

mod tests;

// LiteLLM's except branch stamps a naive process-local time; pydantic writes six fractional digits
fn fallback_timestamp(now: NaiveDateTime) -> Option<RowTimestamp> {
    let text = now.format("%Y-%m-%dT%H:%M:%S%.6f").to_string();
    let encoded = serde_json::to_string(&text).ok()?;
    serde_json::from_str(&encoded).ok()
}

fn authorize_refusal<Access, Sources, ToolsFailure>(
    error: AuthorizeError<<Access as ServerAccessCheck>::Error>,
) -> CatalogRouteError<Access, Sources, ToolsFailure>
where
    Access: ServerAccessCheck,
    Sources: AccessibleServerSources,
    ToolsFailure: StdError + Send + Sync + 'static,
{
    match error {
        AuthorizeError::NotFound(detail) => {
            CatalogError::Refusal(HttpRefusal::object(StatusCode::NOT_FOUND, detail))
        }
        AuthorizeError::Forbidden(detail) => {
            CatalogError::Refusal(HttpRefusal::object(StatusCode::FORBIDDEN, detail))
        }
        AuthorizeError::Access(failure) => CatalogError::Access(failure),
    }
}

fn access_details(server_id: &str) -> AuthorizeDetails {
    let not_found = BTreeMap::from([(
        String::from("error"),
        format!("MCP Server with id {server_id} not found"),
    )]);
    let forbidden = BTreeMap::from([(
        String::from("error"),
        format!(
            "User does not have permission to view mcp server with id {server_id}. \
             You can only view mcp servers that you have access to."
        ),
    )]);
    AuthorizeDetails {
        not_found,
        forbidden,
    }
}

fn resolve_server_row(
    registry: &ServerRegistry,
    stored: Option<McpServerTable>,
    server_id: &str,
    client_ip: Option<&str>,
) -> Option<ResolvedServer> {
    stored.map_or_else(
        || {
            let found = registry
                .server_by_id(server_id, None)
                .filter(|server| {
                    client_ip.is_none() || registry.is_accessible_from_ip(server, client_ip)
                })
                .or_else(|| registry.server_by_name(server_id, client_ip));
            found.map(|server| ResolvedServer {
                table: registry.server_table(server),
                runtime: Some(server.clone()),
                source: ResolutionSource::Registry,
            })
        },
        |table| {
            Some(ResolvedServer {
                table,
                runtime: None,
                source: ResolutionSource::Db,
            })
        },
    )
}

fn catalog_view_allowed(
    registry: &ServerRegistry,
    resolved: Option<&ResolvedServer>,
    view_all: bool,
) -> bool {
    view_all
        && resolved.is_some_and(|found| {
            matches!(
                found.table.approval_status.as_deref(),
                None | Some("active" | "approved")
            ) && registry
                .server_by_id(&found.table.server_id, None)
                .is_some()
        })
}

async fn authorize_row<Access, Sources, ToolsFailure, HealthFailure>(
    views: &CatalogViews<Access, Sources, ToolsFailure, HealthFailure>,
    auth: &UserAPIKeyAuth,
    server_id: &str,
    resolved: Option<ResolvedServer>,
    allow_catalog_view: bool,
) -> Result<McpServerTable, CatalogRouteError<Access, Sources, ToolsFailure>>
where
    Access: ServerAccessCheck,
    Sources: AccessibleServerSources,
    ToolsFailure: StdError + Send + Sync + 'static,
    HealthFailure: StdError + Send + Sync + 'static,
{
    let authorized = authorize_server(
        resolved,
        auth,
        views.access.as_ref(),
        AuthorizeOptions {
            is_admin_view: user_api_key_has_admin_view(auth),
            allow_catalog_view,
            non_admin_missing: NonAdminMissing::NotFound,
        },
        access_details(server_id),
    )
    .await
    .map_err(authorize_refusal::<Access, Sources, ToolsFailure>)?;
    if matches!(&authorized.source, ResolutionSource::Db) {
        views.health.add_server(&authorized.table).await?;
    }
    Ok(authorized.table)
}

async fn checked_row<Access, Sources, ToolsFailure, HealthFailure>(
    views: &CatalogViews<Access, Sources, ToolsFailure, HealthFailure>,
    server_id: &str,
    mut row: McpServerTable,
    include_reachability: bool,
) -> McpServerTable
where
    Access: ServerAccessCheck,
    Sources: AccessibleServerSources,
    ToolsFailure: StdError + Send + Sync + 'static,
    HealthFailure: StdError + Send + Sync + 'static,
{
    match views.health.check_server(server_id).await {
        Ok(checked) => {
            row.status = Some(
                response_status(checked.status, include_reachability).unwrap_or(McpStatus::Unknown),
            );
            row.last_health_check = checked.last_health_check;
            row.health_check_error = checked.health_check_error;
        }
        Err(error) => {
            tracing::debug!(
                server_id = %server_id,
                error = %error,
                "Error performing health check on server"
            );
            row.status = Some(McpStatus::Unknown);
            row.last_health_check = fallback_timestamp(views.clock.now_local());
            row.health_check_error = Some(error.to_string());
        }
    }
    row
}

async fn reveal_server<Access, Sources, ToolsFailure, HealthFailure>(
    views: &CatalogViews<Access, Sources, ToolsFailure, HealthFailure>,
    auth: &UserAPIKeyAuth,
    row: &McpServerTable,
    restricted: bool,
) -> Result<Response, CatalogRouteError<Access, Sources, ToolsFailure>>
where
    Access: ServerAccessCheck,
    Sources: AccessibleServerSources,
    ToolsFailure: StdError + Send + Sync + 'static,
    HealthFailure: StdError + Send + Sync + 'static,
{
    let registry = views.registry.read().await;
    let public_ids = registry.public_mcp_servers();
    let redacted =
        redact_mcp_credentials(row, &registry, public_ids).map_err(CatalogError::Redaction)?;
    let visible = if restricted {
        sanitize_virtual_key(&redacted, &registry, public_ids)
    } else if !user_is_full_admin(auth) {
        sanitize_non_admin(&redacted, &registry, public_ids)
    } else {
        Ok(redacted)
    };
    drop(registry);
    let response = visible.map_err(CatalogError::Redaction)?;
    Ok(Json(response).into_response())
}

pub(crate) async fn fetch_server<Access, Sources, ToolsFailure, HealthFailure>(
    State(views): State<Arc<CatalogViews<Access, Sources, ToolsFailure, HealthFailure>>>,
    caller: Option<Extension<AuthContext>>,
    Path(server_id): Path<String>,
    RawQuery(raw_query): RawQuery,
    request: Request,
) -> Result<Response, CatalogRouteError<Access, Sources, ToolsFailure>>
where
    Access: ServerAccessCheck + 'static,
    Sources: AccessibleServerSources + 'static,
    ToolsFailure: StdError + Send + Sync + 'static,
    HealthFailure: StdError + Send + Sync + 'static,
{
    let source_key = caller.and_then(|extension| extension.0.principal.source_key.0);
    let auth = default_management_auth(source_key.as_ref())?;
    let (_values, [include_reachability]) =
        match read_query(raw_query.as_deref(), ["include_reachability"]) {
            Ok(parsed) => parsed,
            Err(error) => return Ok(error.into_response()),
        };
    let database = get_prisma_client_or_throw(views.database.as_ref(), DATABASE_NOT_CONNECTED)?;
    let (parts, _body) = request.into_parts();
    let facts = request_facts(&parts, &views.network);
    let restricted = restricted_key_request(&auth);
    let stored = database
        .server(&server_id)
        .await
        .map_err(ResolveError::from)?;
    let (resolved, allow_catalog_view) = {
        let registry = views.registry.read().await;
        let resolved =
            resolve_server_row(&registry, stored, &server_id, facts.client_ip.as_deref());
        let view_all = views.mode == ManagementMode::ViewAll && !restricted;
        let allow = catalog_view_allowed(&registry, resolved.as_ref(), view_all);
        drop(registry);
        (resolved, allow)
    };
    let table = authorize_row(&views, &auth, &server_id, resolved, allow_catalog_view).await?;
    let row = checked_row(&views, &server_id, table, include_reachability).await;
    reveal_server(&views, &auth, &row, restricted).await
}
