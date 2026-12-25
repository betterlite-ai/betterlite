use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};

use super::error::MemoryRouteError;
use super::state::MemoryRouteState;
use super::{Caller, memory_caller};
use crate::memory_records::access::assert_write_access;
use crate::memory_records::error::{internal_error, not_found_error, require_database};
use crate::memory_records::models::DeleteResponse;
use crate::memory_records::store::find_memory_for_caller;

// DELETE /v1/memory/{key:path}: only the delete itself sits inside LiteLLM's try
pub(super) async fn delete_memory(
    State(state): State<Arc<MemoryRouteState>>,
    caller: Caller,
    Path(key): Path<String>,
) -> Result<Json<DeleteResponse>, MemoryRouteError> {
    let principal = memory_caller(caller)?;
    let database = require_database(state.database.as_ref())?;
    let row = find_memory_for_caller(&*database.rows, &key, &principal).await?;
    // visibility is not write authority, so a teammate's personal row stays theirs
    assert_write_access(&principal, &row, &*database.teams, &database.access).await?;
    let deleted = database
        .rows
        .delete(&row.memory_id)
        .await
        .map_err(|error| {
            internal_error(
                "Error deleting memory",
                &error,
                "Internal error deleting memory entry.",
            )
        })?;
    if deleted.is_none() {
        return Err(MemoryRouteError::Http(not_found_error(&key)));
    }
    Ok(Json(DeleteResponse { key, deleted: true }))
}
