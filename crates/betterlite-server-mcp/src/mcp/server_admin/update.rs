use std::collections::BTreeSet;
use std::sync::Arc;

use axum::Extension;
use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::managed_resource_rows::ManagedRowsDecodeError;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_db::mcp::table_access::lock::find_identifier_conflict;
use betterlite_db::mcp::table_access::server_reads::db_find_mcp_server_row;
use betterlite_db::mcp::table_access::store::McpTableStore;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_db::mcp_stored_contracts::MCPAuth;
use betterlite_db::mcp_user_credentials::rows::text_field;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_mcp::server_payload::names::validate_and_normalize_payload;
use betterlite_mcp::server_payload::request::UpdateMCPServerRequest;
// ast-grep-ignore: no-long-names - LiteLLM's eligibility rule, owned by B4716
use betterlite_mcp::server_payload::request::is_per_server_oauth_discovery_eligible as discovery_eligible;
use betterlite_mcp::server_payload::rules::identifier_conflict_message;
// the request body model validator runs before the handler, so this crate's Json is only the raw decode
use betterlite_prompts::arguments::json::Json as RequestJson;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;

use crate::mcp::management_access::get_prisma_client_or_throw;
use crate::mcp::server_writes::{ServerWriteError, UpdatedServer};
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::json_body::{BodyError, decode_body};

use super::ports::ValidatedUpdate;
use super::shared::{
    auth_repr, is_admin, redacted_row, registry_flow, touched_by, warn_outruns_sso,
};
use super::{AdminError, DATABASE_WITH_DOCS_MESSAGE, EDIT_SERVER, ServerAdmin, manage};

// The pre-update row; a read failure is remembered so the two checks treat it as "no snapshot"
struct Snapshot {
    row: Option<McpServerTable>,
    read_failed: bool,
}

pub(super) async fn edit_mcp_server(
    State(state): State<ServerAdmin>,
    caller: Option<Extension<AuthContext>>,
    validated: Option<Extension<ValidatedUpdate>>,
    body: Bytes,
) -> Result<(StatusCode, Json<McpServerTable>), AdminError> {
    let mut update = match validated {
        Some(Extension(request)) => request,
        None => {
            // The standalone router also accepts requests without the gateway's validation layer.
            let value = decode_body::<RequestJson>(&body)?;
            let payload = UpdateMCPServerRequest::from_value(&value, &state.rules.stdio)?;
            ValidatedUpdate {
                payload: Box::new(payload),
                fields_set: top_level_keys(&value),
                oversized: None,
            }
        }
    };
    let updated = manage(caller, EDIT_SERVER, move |auth| async move {
        apply_update(&state, &auth, &mut update).await
    })
    .await?;
    Ok((StatusCode::ACCEPTED, Json(updated)))
}

fn top_level_keys(value: &RequestJson) -> BTreeSet<String> {
    value
        .as_object()
        .map_or_else(BTreeSet::new, |fields| fields.keys().cloned().collect())
}

async fn apply_update(
    state: &ServerAdmin,
    auth: &UserAPIKeyAuth,
    update: &mut ValidatedUpdate,
) -> Result<McpServerTable, AdminError> {
    let payload = update.payload.as_mut();
    let fields_set = &update.fields_set;
    let database = get_prisma_client_or_throw(state.database.as_ref(), DATABASE_WITH_DOCS_MESSAGE)?;
    validate_and_normalize_payload(payload, &state.rules)?;
    if !is_admin(auth) {
        return Err(AdminError::UpdateForbidden);
    }
    let snapshot = load_snapshot(state, &payload.server_id).await;
    check_discovery(payload, fields_set, &snapshot)?;
    check_dcr(payload, &snapshot)?;
    let updated = write_update(state, database, update, &touched_by(auth)).await?;
    warn_outruns_sso(state, &updated);
    // unlike create, an error here is unhandled: LiteLLM has no try around these two calls
    state
        .mutator
        .update(&updated)
        .await
        .map_err(AdminError::Registry)?;
    state.mutator.reload().await.map_err(AdminError::Registry)?;
    purge_stale(state, snapshot.row.as_ref(), &updated).await;
    redacted_row(state, &updated).await
}

// A rejected write skips the locked update, which normally reports conflicts before a missing row.
async fn check_target(
    database: &Arc<PostgresStore>,
    update: &ValidatedUpdate,
) -> Result<(), AdminError> {
    let payload = &update.payload;
    let stores = RoutedStores::writer_only(Arc::clone(database));
    let table = McpTableStore::new(Some(stores.client()), redis_config_change_publisher(None))
        .map_err(AdminError::Lookup)?;
    // The advisory snapshot may fail to decode unrelated metadata on an existing row.
    let stored = db_find_mcp_server_row(&table, &payload.server_id)
        .await
        .map_err(AdminError::Lookup)?;
    let alias = payload.alias.as_deref();
    let name = if alias.is_none_or(str::is_empty)
        && update.fields_set.contains("alias")
        && !update.fields_set.contains("server_name")
    {
        stored
            .as_ref()
            .and_then(|row| text_field(row, "server_name"))
    } else {
        payload.server_name.as_deref()
    };
    if let Some(conflict) = find_identifier_conflict(&table, name, alias, Some(&payload.server_id))
        .await
        .map_err(AdminError::Lookup)?
    {
        return Err(AdminError::Conflict {
            message: identifier_conflict_message(&conflict),
        });
    }
    if stored.is_none() {
        return Err(AdminError::NotFoundUpdate {
            server_id: payload.server_id.clone(),
        });
    }
    Ok(())
}

async fn load_snapshot(state: &ServerAdmin, server_id: &str) -> Snapshot {
    match state.store.get_server(server_id).await {
        Ok(row) => Snapshot {
            row,
            read_failed: false,
        },
        Err(error) => {
            tracing::warn!(
                "MCP server {server_id}: could not snapshot the pre-update record; skipping the stale-token check: {error}"
            );
            Snapshot {
                row: None,
                read_failed: true,
            }
        }
    }
}

// Each field comes from the payload when the caller sent it and from the snapshot otherwise
fn check_discovery(
    payload: &UpdateMCPServerRequest,
    fields_set: &BTreeSet<String>,
    snapshot: &Snapshot,
) -> Result<(), AdminError> {
    if !payload.per_server_oauth_discovery {
        return Ok(());
    }
    let Some(row) = snapshot.row.as_ref() else {
        return if snapshot.read_failed {
            Err(AdminError::DiscoveryNotEligible)
        } else {
            Ok(())
        };
    };
    let auth_type = if fields_set.contains("auth_type") {
        payload.auth_type
    } else {
        row.auth_type
    };
    let flow = if fields_set.contains("oauth2_flow") {
        payload.oauth2_flow
    } else {
        row.oauth2_flow.map(registry_flow)
    };
    let delegated = if fields_set.contains("delegate_auth_to_upstream") {
        payload.delegate_auth_to_upstream
    } else {
        row.delegate_auth_to_upstream.0
    };
    if discovery_eligible(auth_type, flow, delegated) {
        return Ok(());
    }
    Err(AdminError::DiscoveryNotEligible)
}

// The DCR bridge reads the stored auth_type when the payload does not carry one
fn check_dcr(payload: &UpdateMCPServerRequest, snapshot: &Snapshot) -> Result<(), AdminError> {
    if payload.dcr_bridge != Some(true) || payload.auth_type.is_some() {
        return Ok(());
    }
    if snapshot.row.is_none() && !snapshot.read_failed {
        return Ok(());
    }
    let stored = snapshot.row.as_ref().and_then(|row| row.auth_type);
    if matches!(
        stored,
        Some(MCPAuth::TruePassthrough | MCPAuth::OauthDelegate)
    ) {
        return Ok(());
    }
    Err(AdminError::DcrNotAllowed {
        stored: auth_repr(stored),
    })
}

async fn write_update(
    state: &ServerAdmin,
    database: &Arc<PostgresStore>,
    update: &ValidatedUpdate,
    touched_by: &str,
) -> Result<McpServerTable, AdminError> {
    let field = if let Some(name) = update.oversized.as_deref() {
        name
    } else {
        let payload = &update.payload;
        match state
            .store
            .update(payload, touched_by, &update.fields_set)
            .await
        {
            Ok(UpdatedServer::Updated(Some(server))) => return Ok(*server),
            Ok(UpdatedServer::Updated(None)) => {
                return Err(AdminError::NotFoundUpdate {
                    server_id: payload.server_id.clone(),
                });
            }
            Ok(UpdatedServer::Conflict(conflict)) => {
                return Err(AdminError::Conflict {
                    message: identifier_conflict_message(&conflict),
                });
            }
            Err(ServerWriteError::Table(McpTableError::Decode(
                ManagedRowsDecodeError::TooLarge { .. },
            ))) => "credentials",
            Err(error) => return Err(AdminError::Write(error)),
        }
    };
    check_target(database, update).await?;
    Err(AdminError::Body(BodyError::value_error(
        &["body", field],
        "MCP server field exceeds the storage limit".to_owned(),
    )))
}

// A mint-relevant change invalidates the tokens cached for the old configuration; the purge never fails the edit
async fn purge_stale(
    state: &ServerAdmin,
    before: Option<&McpServerTable>,
    updated: &McpServerTable,
) {
    let Some(row) = before else {
        return;
    };
    if !state.tokens.identity_changed(row, updated) {
        return;
    }
    match state.tokens.purge(&updated.server_id).await {
        Ok(0) => {}
        Ok(count) => tracing::info!(
            "MCP server {}: purged {count} stale per-user OAuth token(s) after a mint-relevant config change",
            updated.server_id
        ),
        Err(error) => tracing::warn!(
            "MCP server {}: failed to purge stale per-user OAuth tokens after config change: {error}",
            updated.server_id
        ),
    }
}

mod tests;
