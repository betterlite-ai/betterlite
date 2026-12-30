use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use betterlite_server_base::json_body::decode_body;

use super::create::new_memory;
use super::error::MemoryRouteError;
use super::state::{MemoryDatabase, MemoryRouteState};
use super::table::MemoryChanges;
use super::{Caller, memory_caller};
use crate::memory_records::access::assert_write_access;
use crate::memory_records::caller::MemoryCaller;
use crate::memory_records::error::{
    MemoryHttpError, duplicate_key_error, internal_error, not_found_error, require_database,
};
use crate::memory_records::models::{CreateRequest, MemoryRow, UpdateRequest};
use crate::memory_records::store::find_visible_memory_or_none;
use crate::memory_records::unique::is_table_unique_violation;

const UPSERT_LOG: &str = "Error upserting memory";
const UPSERT_DETAIL: &str = "Internal error updating memory entry.";

// PUT /v1/memory/{key:path}
pub(super) async fn upsert_memory(
    State(state): State<Arc<MemoryRouteState>>,
    caller: Caller,
    Path(key): Path<String>,
    body: Bytes,
) -> Result<Json<MemoryRow>, MemoryRouteError> {
    let principal = memory_caller(caller)?;
    let request: UpdateRequest =
        decode_body(&body).map_err(|error| MemoryRouteError::Body(error.typed(&[])))?;
    let database = require_database(state.database.as_ref())?;
    let changes = update_data(&principal, &request)?;
    // HTTP errors leave LiteLLM's try unchanged, and every other failure becomes its internal error
    match upsert(database, &principal, &key, &request, &changes).await {
        Ok(Some(row)) => Ok(Json(row)),
        Ok(None) => Err(MemoryRouteError::Http(not_found_error(&key))),
        Err(failure @ (MemoryRouteError::Store(_) | MemoryRouteError::Metadata(_))) => Err(
            MemoryRouteError::Http(internal_error(UPSERT_LOG, &failure, UPSERT_DETAIL)),
        ),
        Err(
            passed @ (MemoryRouteError::Unauthenticated
            | MemoryRouteError::Auth(_)
            | MemoryRouteError::Caller(_)
            | MemoryRouteError::Body(_)
            | MemoryRouteError::Query(_)
            | MemoryRouteError::Http(_)),
        ) => Err(passed),
    }
}

// the update data from the fields the body sent; metadata the body set to null is stored as the JSON literal null
fn update_data(
    principal: &MemoryCaller,
    request: &UpdateRequest,
) -> Result<MemoryChanges, MemoryRouteError> {
    let value = request.value().map(str::to_owned);
    let metadata = request
        .metadata_column()
        .map_err(MemoryRouteError::Metadata)?;
    if value.is_none() && metadata.is_none() {
        return Err(MemoryRouteError::Http(MemoryHttpError {
            status: StatusCode::BAD_REQUEST,
            detail: "Request body must include at least one of: value, metadata.".to_owned(),
        }));
    }
    Ok(MemoryChanges {
        value,
        metadata,
        updated_by: principal.user_id.clone(),
    })
}

// upsert_memory's try block: update the row the caller sees, or create one and fall back to an update when a concurrent write took the key
async fn upsert(
    database: &MemoryDatabase,
    principal: &MemoryCaller,
    key: &str,
    request: &UpdateRequest,
    changes: &MemoryChanges,
) -> Result<Option<MemoryRow>, MemoryRouteError> {
    if let Some(existing) = find_visible_memory_or_none(&*database.rows, key, principal).await? {
        return update_visible(database, principal, &existing, changes).await;
    }
    let Some(value) = request.value() else {
        return Err(MemoryRouteError::Http(MemoryHttpError {
            status: StatusCode::BAD_REQUEST,
            detail: "Cannot create a new memory via PUT without a 'value'.".to_owned(),
        }));
    };
    let create = CreateRequest {
        key: key.to_owned(),
        value: value.to_owned(),
        metadata: request.metadata.clone().flatten(),
        user_id: request.user_id.clone().flatten(),
        team_id: request.team_id.clone().flatten(),
    };
    let row = new_memory(principal, create)?;
    match database.rows.create(&row).await {
        Ok(created) => Ok(Some(created)),
        Err(error) if is_table_unique_violation(&error) => {
            let Some(winner) = find_visible_memory_or_none(&*database.rows, key, principal).await?
            else {
                // the key exists but belongs to a scope this caller cannot see
                return Err(MemoryRouteError::Http(duplicate_key_error(key)));
            };
            update_visible(database, principal, &winner, changes).await
        }
        Err(error) => Err(MemoryRouteError::Store(error)),
    }
}

// the same write check on the first lookup and after the race, then the update by memory_id
async fn update_visible(
    database: &MemoryDatabase,
    principal: &MemoryCaller,
    row: &MemoryRow,
    changes: &MemoryChanges,
) -> Result<Option<MemoryRow>, MemoryRouteError> {
    assert_write_access(principal, row, &*database.teams, &database.access).await?;
    database
        .rows
        .update(&row.memory_id, changes)
        .await
        .map_err(MemoryRouteError::Store)
}
