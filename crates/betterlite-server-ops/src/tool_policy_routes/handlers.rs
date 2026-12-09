use std::sync::{Arc, PoisonError};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::tool_policy_store::blockers::{BlockedChange, change_blocked_tools};
use betterlite_db::tool_policy_store::policy_update::update_tool_policy;
use betterlite_db::tool_policy_store::records::{ToolPolicyUpdate, UuidToolIdGenerator};
use betterlite_db::tool_policy_store::refresh::{ToolPolicyStore, sync_tool_policy_from_db};
use betterlite_db::tool_records::records::{
    ToolInputPolicy, ToolPolicyUpdateRequest, ToolPolicyUpdateResponse,
};
use betterlite_server_base::auth_context::AuthContext;
use serde::Serialize;

use crate::db_settings_reload::ports::NoReconnect;
use crate::tool_policy_routes::decode::{decode_override_query, decode_tool_policy};
use crate::tool_policy_routes::error::ToolPolicyError;
use crate::tool_policy_routes::resolve::{Scoped, object_permission_id};
use crate::tool_policy_routes::state::ToolPolicyState;

pub(crate) async fn update_policy(
    State(state): State<Arc<ToolPolicyState>>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Result<Json<ToolPolicyUpdateResponse>, ToolPolicyError> {
    let request = decode_tool_policy(&body)?;
    let database = state.store.as_deref().ok_or(ToolPolicyError::NoDatabase)?;
    let authenticated = caller.map(|Extension(context)| context);
    let response = match (&request.team_id, &request.key_hash) {
        (Some(team), None) => {
            update_scoped(&state, database, &request, Scoped::Team(team.as_str())).await?
        }
        (None, Some(key)) => {
            update_scoped(&state, database, &request, Scoped::Key(key.as_str())).await?
        }
        (Some(_), Some(_)) => return Err(ToolPolicyError::scope_exclusive()),
        (None, None) => update_global(&state, database, &request, authenticated.as_ref()).await?,
    };
    Ok(Json(response))
}

async fn update_scoped(
    state: &ToolPolicyState,
    database: &PostgresStore,
    request: &ToolPolicyUpdateRequest,
    scope: Scoped<'_>,
) -> Result<ToolPolicyUpdateResponse, ToolPolicyError> {
    let Some(permission_id) = object_permission_id(database, scope).await? else {
        return Err(ToolPolicyError::scope_not_found());
    };
    let change = if request.input_policy == Some(ToolInputPolicy::Blocked) {
        BlockedChange::Add
    } else {
        BlockedChange::Remove
    };
    let client = database.session().await.map_err(failure)?;
    let changed = change_blocked_tools(
        Some(client),
        state.bounds(),
        &permission_id,
        &request.tool_name,
        change,
    )
    .await;
    if !changed {
        return Err(ToolPolicyError::override_write_failed(&request.tool_name));
    }
    refresh_if_initialized(state, database).await?;
    Ok(ToolPolicyUpdateResponse {
        tool_name: request.tool_name.clone(),
        input_policy: request.input_policy,
        output_policy: request.output_policy,
        updated: true,
        team_id: request.team_id.clone(),
        key_hash: request.key_hash.clone(),
    })
}

async fn update_global(
    state: &ToolPolicyState,
    database: &PostgresStore,
    request: &ToolPolicyUpdateRequest,
    caller: Option<&AuthContext>,
) -> Result<ToolPolicyUpdateResponse, ToolPolicyError> {
    if request.input_policy.is_none() && request.output_policy.is_none() {
        return Err(ToolPolicyError::missing_global_policy());
    }
    let updated_by = caller
        .and_then(|context| context.principal.user.as_ref())
        .map(|user| user.id.clone());
    let client = database.session().await.map_err(failure)?;
    let update = ToolPolicyUpdate {
        tool_name: &request.tool_name,
        updated_by: updated_by.as_deref(),
        input_policy: request.input_policy,
        output_policy: request.output_policy,
    };
    let updated = update_tool_policy(
        Some(client),
        &UuidToolIdGenerator,
        state.bounds(),
        &update,
        (state.now)(),
    )
    .await;
    let Some(row) = updated else {
        return Err(ToolPolicyError::policy_write_failed(&request.tool_name));
    };
    refresh_if_initialized(state, database).await?;
    Ok(ToolPolicyUpdateResponse {
        tool_name: row.tool_name,
        input_policy: Some(row.input_policy),
        output_policy: Some(row.output_policy),
        updated: true,
        team_id: None,
        key_hash: None,
    })
}

#[derive(Serialize)]
pub(crate) struct DeletedOverride {
    pub(crate) deleted: bool,
    pub(crate) tool_name: String,
}

pub(crate) async fn delete_override(
    state: &ToolPolicyState,
    _caller: Option<Extension<AuthContext>>,
    tool_name: &str,
    raw_query: &[u8],
) -> Result<Json<DeletedOverride>, ToolPolicyError> {
    let query = decode_override_query(raw_query);
    let database = state.store.as_deref().ok_or(ToolPolicyError::NoDatabase)?;
    let scope = match (query.team_id.as_deref(), query.key_hash.as_deref()) {
        (Some(team), None) => Scoped::Team(team),
        (None, Some(key)) => Scoped::Key(key),
        (Some(_), Some(_)) => return Err(ToolPolicyError::scope_exclusive()),
        (None, None) => return Err(ToolPolicyError::missing_override_scope()),
    };
    let Some(permission_id) = object_permission_id(database, scope).await? else {
        return Err(ToolPolicyError::scope_not_found());
    };
    let client = database.session().await.map_err(failure)?;
    let removed = change_blocked_tools(
        Some(client),
        state.bounds(),
        &permission_id,
        tool_name,
        BlockedChange::Remove,
    )
    .await;
    if !removed {
        return Err(ToolPolicyError::override_missing(tool_name));
    }
    refresh_if_initialized(state, database).await?;
    Ok(Json(DeletedOverride {
        deleted: true,
        tool_name: tool_name.to_owned(),
    }))
}

async fn refresh_if_initialized(
    state: &ToolPolicyState,
    database: &PostgresStore,
) -> Result<(), ToolPolicyError> {
    let initialized = state
        .registry
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .initialized;
    if !initialized {
        return Ok(());
    }
    let store = ToolPolicyStore {
        database,
        registry: state.registry.as_ref(),
        bounds: state.bounds(),
    };
    sync_tool_policy_from_db(&store, None::<&mut NoReconnect>)
        .await
        .map_err(failure)
}

fn failure(source: impl std::fmt::Display) -> ToolPolicyError {
    ToolPolicyError::Failed {
        detail: source.to_string(),
    }
}
