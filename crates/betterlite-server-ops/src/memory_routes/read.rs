use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};

use super::error::MemoryRouteError;
use super::state::MemoryRouteState;
use super::{Caller, memory_caller};
use crate::memory_records::error::require_database;
use crate::memory_records::models::MemoryRow;
use crate::memory_records::store::find_memory_for_caller;

// GET /v1/memory/{key:path}: LiteLLM runs the lookup outside a try, so a store failure is the global 500
pub(super) async fn get_memory(
    State(state): State<Arc<MemoryRouteState>>,
    caller: Caller,
    Path(key): Path<String>,
) -> Result<Json<MemoryRow>, MemoryRouteError> {
    let principal = memory_caller(caller)?;
    let database = require_database(state.database.as_ref())?;
    let row = find_memory_for_caller(&*database.rows, &key, &principal).await?;
    Ok(Json(row))
}
