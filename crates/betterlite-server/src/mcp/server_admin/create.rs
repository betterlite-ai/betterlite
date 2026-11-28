use axum::Extension;
use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_mcp::registry::resolution::{DbLookup, ResolveTarget, resolve_server};
use betterlite_mcp::server_payload::names::validate_and_normalize_payload;
use betterlite_mcp::server_payload::request::NewMCPServerRequest;
use betterlite_mcp::server_payload::rules::{
    identifier_conflict_message, stamp_omitted_oauth2_flow,
};
// the request body model validator runs before the handler, so this crate's Json is only the raw decode
use betterlite_prompts::arguments::json::Json as RequestJson;

use crate::auth::auth_identity::AuthContext;
use crate::mcp::server_writes::CreatedServer;
use crate::search_tool_routes::body::decode_body;

use super::ports::StoreLookup;
use super::shared::{is_admin, redacted_row, require_database, touched_by, warn_outruns_sso};
use super::{AdminError, CREATE_SERVER, DATABASE_MESSAGE, ServerAdmin};

const RESERVED_IDS: [&str; 2] = ["all-team-mcpservers", "all-proxy-mcpservers"];

// POST /v1/mcp/server: the body parses first (FastAPI's 422), then B865 wraps every step below
pub(super) async fn add_mcp_server(
    State(state): State<ServerAdmin>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Result<(StatusCode, Json<McpServerTable>), AdminError> {
    let value = decode_body::<RequestJson>(&body)?;
    let mut payload = NewMCPServerRequest::from_value(&value, &state.rules.stdio)?;
    let routes = &state;
    let created = state
        .manage(caller, CREATE_SERVER, move |auth| async move {
            create_server(routes, &auth, &mut payload).await
        })
        .await?;
    Ok((StatusCode::CREATED, Json(created)))
}

async fn create_server(
    state: &ServerAdmin,
    auth: &UserAPIKeyAuth,
    payload: &mut NewMCPServerRequest,
) -> Result<McpServerTable, AdminError> {
    require_database(state.database.as_deref(), DATABASE_MESSAGE)?;
    validate_and_normalize_payload(payload, &state.rules)?;
    stamp_omitted_oauth2_flow(payload);
    if !is_admin(auth) {
        return Err(AdminError::CreateForbidden);
    }
    check_reserved(payload.server_id.as_deref())?;
    check_existing(state, payload.server_id.as_deref()).await?;
    // a caller cannot plant a pending submission: the create route always writes an active server
    payload.approval_status = Some(String::from("active"));
    payload.submitted_by = None;
    payload.submitted_at = None;
    let created = write_server(state, payload, &touched_by(auth)).await?;
    warn_outruns_sso(state, &created);
    refresh_registry(state, &created).await;
    redacted_row(state, &created).await
}

fn check_reserved(server_id: Option<&str>) -> Result<(), AdminError> {
    let Some(server_id) = server_id else {
        return Ok(());
    };
    if RESERVED_IDS.contains(&server_id) {
        return Err(AdminError::ReservedId {
            server_id: server_id.to_owned(),
        });
    }
    Ok(())
}

// B4731's resolve_server: a database row and a config server both make the id "already exists"
async fn check_existing(state: &ServerAdmin, server_id: Option<&str>) -> Result<(), AdminError> {
    let Some(server_id) = server_id else {
        return Ok(());
    };
    let lookup = StoreLookup(state.store.as_ref());
    let db_lookup: &dyn DbLookup = &lookup;
    let target = ResolveTarget {
        server_id,
        id_client_ip: None,
        name_client_ip: None,
        match_name: false,
    };
    let registry = state.registry.read().await;
    let found = resolve_server(&registry, target, None, Some(db_lookup))
        .await
        .map_err(AdminError::Resolve)?;
    if found.is_some() {
        return Err(AdminError::AlreadyExists {
            server_id: server_id.to_owned(),
        });
    }
    Ok(())
}

async fn write_server(
    state: &ServerAdmin,
    payload: &NewMCPServerRequest,
    touched_by: &str,
) -> Result<McpServerTable, AdminError> {
    match state.store.create(payload, touched_by).await {
        Ok(CreatedServer::Created(server)) => Ok(*server),
        Ok(CreatedServer::Conflict(conflict)) => Err(AdminError::Conflict {
            message: identifier_conflict_message(&conflict),
        }),
        Err(error) => {
            tracing::error!("Error creating mcp server: {error}");
            Err(AdminError::CreateFailed {
                message: error.to_string(),
            })
        }
    }
}

// Best effort after the commit: a failure is logged and the request still succeeds, while a skipped reload is not attempted
async fn refresh_registry(state: &ServerAdmin, server: &McpServerTable) {
    let failure = match state.mutator.add(server).await {
        Ok(()) => state.mutator.reload().await.err(),
        Err(error) => Some(error),
    };
    if let Some(error) = failure {
        tracing::error!(
            "MCP server {} created but in-memory registry refresh failed: {error}",
            server.server_id
        );
    }
}

mod tests;
