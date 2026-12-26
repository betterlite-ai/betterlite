use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Json;
use axum::extract::{RawQuery, State};
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_server_management::key_list::query::values::{IntegerBounds, integer_param};

use super::error::MemoryRouteError;
use super::state::MemoryRouteState;
use super::table::{MemoryPage, MemoryTable};
use super::{Caller, memory_caller};
use crate::memory_records::error::{internal_error, require_database};
use crate::memory_records::filter::{MemoryWhere, key_filter, visibility_filter};
use crate::memory_records::models::ListResponse;

const PAGE: IntegerBounds = IntegerBounds {
    name: "page",
    default: 1,
    minimum: 1,
    maximum: i64::MAX,
};

const PAGE_SIZE: IntegerBounds = IntegerBounds {
    name: "page_size",
    default: 50,
    minimum: 1,
    maximum: 500,
};

// list_memory's query parameters once FastAPI bound them
struct ListParams {
    key: Option<String>,
    key_prefix: Option<String>,
    search: Option<String>,
    page: i64,
    page_size: i64,
}

// GET /v1/memory
pub(super) async fn list_memory(
    State(state): State<Arc<MemoryRouteState>>,
    caller: Caller,
    RawQuery(query): RawQuery,
) -> Result<Json<ListResponse>, MemoryRouteError> {
    let principal = memory_caller(caller)?;
    let params = list_params(query.as_deref())?;
    let database = require_database(state.database.as_ref())?;
    let keys = key_filter(
        params.search.as_deref(),
        params.key_prefix.as_deref(),
        params.key.as_deref(),
    );
    // both sides can carry an OR, so they join under one AND instead of merging their keys
    let filter = match (keys, visibility_filter(&principal)) {
        (only_keys, None) => only_keys,
        (None, Some(visibility)) => Some(visibility),
        (Some(matched), Some(visibility)) => Some(MemoryWhere::AllOf {
            all_of: vec![matched, visibility],
        }),
    };
    let page = MemoryPage {
        skip: params
            .page
            .saturating_sub(1)
            .saturating_mul(params.page_size),
        take: params.page_size,
    };
    let listed = list_rows(&*database.rows, filter.as_ref(), page)
        .await
        .map_err(|error| {
            internal_error(
                "Error listing memory",
                &error,
                "Internal error listing memory entries.",
            )
        })?;
    Ok(Json(listed))
}

// FastAPI binds the parameters in signature order and reports every bad one together
fn list_params(query: Option<&str>) -> Result<ListParams, MemoryRouteError> {
    // Starlette keeps the last value of a repeated parameter, and so does collecting into a map
    let values: BTreeMap<String, String> =
        form_urlencoded::parse(query.unwrap_or_default().as_bytes())
            .into_owned()
            .collect();
    let mut issues = Vec::new();
    let page = integer_param(values.get("page").map(String::as_str), PAGE, &mut issues);
    let page_size = integer_param(
        values.get("page_size").map(String::as_str),
        PAGE_SIZE,
        &mut issues,
    );
    if !issues.is_empty() {
        return Err(MemoryRouteError::Query(issues));
    }
    Ok(ListParams {
        key: values.get("key").cloned(),
        key_prefix: values.get("key_prefix").cloned(),
        search: values.get("search").cloned(),
        page,
        page_size,
    })
}

// the count and the page read through the same filter
async fn list_rows(
    rows: &dyn MemoryTable,
    filter: Option<&MemoryWhere>,
    page: MemoryPage,
) -> Result<ListResponse, TableError> {
    let total = rows.count(filter).await?;
    let memories = rows.find_page(filter, page).await?;
    Ok(ListResponse { memories, total })
}
