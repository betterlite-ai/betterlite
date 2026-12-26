use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use betterlite_server_base::json_body::decode_body;

use super::error::MemoryRouteError;
use super::state::MemoryRouteState;
use super::table::NewMemory;
use super::{Caller, memory_caller};
use crate::memory_records::caller::MemoryCaller;
use crate::memory_records::error::{duplicate_key_error, internal_error, require_database};
use crate::memory_records::models::{CreateRequest, MemoryRow};
use crate::memory_records::scope::resolve_scope;
use crate::memory_records::unique::is_table_unique_violation;

// POST /v1/memory
pub(super) async fn create_memory(
    State(state): State<Arc<MemoryRouteState>>,
    caller: Caller,
    body: Bytes,
) -> Result<Json<MemoryRow>, MemoryRouteError> {
    let principal = memory_caller(caller)?;
    let request: CreateRequest =
        decode_body(&body).map_err(|error| MemoryRouteError::Body(error.typed(&[])))?;
    let database = require_database(state.database.as_ref())?;
    let row = new_memory(&principal, request)?;
    match database.rows.create(&row).await {
        Ok(created) => Ok(Json(created)),
        // the key is unique across every scope, so any duplicate is a 409
        Err(error) if is_table_unique_violation(&error) => {
            Err(MemoryRouteError::Http(duplicate_key_error(&row.key)))
        }
        Err(error) => Err(MemoryRouteError::Http(internal_error(
            "Error creating memory",
            &error,
            "Internal error creating memory entry.",
        ))),
    }
}

// the create_data POST builds and PUT builds for a key nobody can see: resolved scope, the caller as author, metadata only when not null
pub(super) fn new_memory(
    principal: &MemoryCaller,
    request: CreateRequest,
) -> Result<NewMemory, MemoryRouteError> {
    let scope = resolve_scope(
        principal,
        request.user_id.as_deref(),
        request.team_id.as_deref(),
    )?;
    let metadata = request
        .metadata_column()
        .map_err(MemoryRouteError::Metadata)?;
    Ok(NewMemory {
        key: request.key,
        value: request.value,
        metadata,
        user_id: scope.user_id,
        team_id: scope.team_id,
        author: principal.user_id.clone(),
    })
}
