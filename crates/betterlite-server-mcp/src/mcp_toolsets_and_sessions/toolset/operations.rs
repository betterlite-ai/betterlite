use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, user_api_key_has_admin_view};
use betterlite_config::sections::mcp_toolset_storage::table::Patch;
use betterlite_config::sections::mcp_toolset_storage::{
    MCPToolset, MCPToolsetStorageError, NewMCPToolsetRequest, UpdateMCPToolsetRequest,
};
use betterlite_core::api::managed_resource_store::is_proxy_admin;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::postgres_store::errors::is_unique_violation;
use betterlite_mcp::auth::object_permission_hydration::record::McpAuth;

use crate::mcp::management_access::get_prisma_client_or_throw;

use super::super::audit::touched_by;
use super::super::error::RouteError;
use super::super::{DATABASE_MESSAGE, ToolsetState};

// LiteLLM's database check, PROXY_ADMIN gate and changed-by actor, shared by POST and PUT
fn admin_actor(
    state: &ToolsetState,
    auth: &UserAPIKeyAuth,
    principal: Option<&Principal>,
    changed_by: Option<&str>,
    forbidden: RouteError,
) -> Result<String, RouteError> {
    get_prisma_client_or_throw(state.database.as_deref(), DATABASE_MESSAGE)?;
    if !is_proxy_admin(principal) {
        return Err(forbidden);
    }
    touched_by(changed_by, auth)
}

// POST /toolset: the duplicate name becomes the 409 and the write clears the whole toolset cache
pub(super) async fn create_toolset(
    state: &ToolsetState,
    auth: &UserAPIKeyAuth,
    principal: Option<&Principal>,
    payload: &NewMCPToolsetRequest,
    changed_by: Option<&str>,
) -> Result<MCPToolset, RouteError> {
    let actor = admin_actor(
        state,
        auth,
        principal,
        changed_by,
        RouteError::CreateForbidden,
    )?;
    match state.store.create(payload, &actor).await {
        Ok(created) => {
            state.cache.invalidate(None);
            Ok(created)
        }
        Err(error) if is_duplicate_name(&error) => Err(RouteError::Duplicate {
            message: format!("A toolset named '{}' already exists.", payload.toolset_name),
        }),
        Err(error) => Err(RouteError::Store(error)),
    }
}

// GET /toolset: an admin view filters by its own permission list, every other key by its grants
pub(super) async fn list_toolsets(
    state: &ToolsetState,
    auth: &UserAPIKeyAuth,
) -> Result<Vec<MCPToolset>, RouteError> {
    get_prisma_client_or_throw(state.database.as_deref(), DATABASE_MESSAGE)?;
    if user_api_key_has_admin_view(auth) {
        let permission = McpAuth::from_auth(auth)
            .map_err(RouteError::ObjectPermission)?
            .object_permission;
        let toolset_ids = permission.and_then(|row| row.mcp_toolsets);
        return Ok(state.store.list(toolset_ids.as_deref()).await);
    }
    let granted = state.grants.granted_toolset_ids(auth).await;
    if granted.is_empty() {
        return Ok(Vec::new());
    }
    let toolset_ids: Vec<String> = granted.into_iter().collect();
    Ok(state.store.list(Some(toolset_ids.as_slice())).await)
}

// GET /toolset/{toolset_id}: an admin view reads any row, every other key only a granted one
pub(super) async fn get_toolset(
    state: &ToolsetState,
    auth: &UserAPIKeyAuth,
    toolset_id: &str,
) -> Result<MCPToolset, RouteError> {
    get_prisma_client_or_throw(state.database.as_deref(), DATABASE_MESSAGE)?;
    if !user_api_key_has_admin_view(auth) {
        let granted = state.grants.granted_toolset_ids(auth).await;
        if !granted.contains(toolset_id) {
            return Err(RouteError::DetailForbidden);
        }
    }
    state
        .store
        .get(toolset_id)
        .await
        .map_err(RouteError::Store)?
        .ok_or_else(|| RouteError::NotFound {
            toolset_id: toolset_id.to_owned(),
        })
}

// PUT /toolset: a missing row is the 404 and a duplicate name the 409, then that one entry is evicted
pub(super) async fn update_toolset(
    state: &ToolsetState,
    auth: &UserAPIKeyAuth,
    principal: Option<&Principal>,
    update: &UpdateMCPToolsetRequest,
    changed_by: Option<&str>,
) -> Result<MCPToolset, RouteError> {
    let actor = admin_actor(
        state,
        auth,
        principal,
        changed_by,
        RouteError::UpdateForbidden,
    )?;
    let row = state.store.update(update, &actor).await.map_err(|error| {
        if is_duplicate_name(&error) {
            return RouteError::Duplicate {
                message: duplicate_message(&update.toolset_name),
            };
        }
        RouteError::Store(error)
    })?;
    let Some(updated) = row else {
        return Err(RouteError::NotFound {
            toolset_id: update.toolset_id.clone(),
        });
    };
    state.cache.invalidate(Some(update.toolset_id.as_str()));
    Ok(updated)
}

// DELETE /toolset/{toolset_id}: LiteLLM writes no touched_by here, so only the row and its cache
pub(super) async fn delete_toolset(
    state: &ToolsetState,
    principal: Option<&Principal>,
    toolset_id: &str,
) -> Result<(), RouteError> {
    get_prisma_client_or_throw(state.database.as_deref(), DATABASE_MESSAGE)?;
    if !is_proxy_admin(principal) {
        return Err(RouteError::DeleteForbidden);
    }
    let deleted = state
        .store
        .delete(toolset_id)
        .await
        .map_err(RouteError::Store)?;
    if deleted.is_none() {
        return Err(RouteError::NotFound {
            toolset_id: toolset_id.to_owned(),
        });
    }
    state.cache.invalidate(Some(toolset_id));
    Ok(())
}

// LiteLLM's except UniqueViolationError: only a unique-name violation is the 409
const fn is_duplicate_name(error: &MCPToolsetStorageError) -> bool {
    match error {
        MCPToolsetStorageError::Table(TableError::Database(database)) => {
            is_unique_violation(database)
        }
        MCPToolsetStorageError::Table(
            TableError::Batch(_)
            | TableError::Row(_)
            | TableError::MissingRow
            | TableError::RowCount { .. }
            | TableError::Publish { .. },
        )
        | MCPToolsetStorageError::Tools(_) => false,
    }
}

// LiteLLM names the toolset only when the body sent a name; an absent or null one leaves the generic message
fn duplicate_message(toolset_name: &Patch<String>) -> String {
    match toolset_name {
        Patch::Set(name) => format!("A toolset named '{name}' already exists."),
        Patch::Keep | Patch::Clear => String::from("A toolset with that name already exists."),
    }
}
