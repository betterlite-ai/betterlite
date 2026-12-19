use axum::http::StatusCode;
use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, user_api_key_has_admin_view};

use super::super::error::JwtMappingFailure;
use super::super::types::{JwtMappingListResponse, JwtMappingResponse};
use super::{
    INFO_FAILED, INFO_FORBIDDEN, JwtMappingState, LIST_FAILED, LIST_FORBIDDEN, MAPPING_NOT_FOUND,
    database, failure,
};

pub async fn list_mappings(
    state: &JwtMappingState,
    caller: &UserAPIKeyAuth,
    page: i64,
    size: i64,
) -> Result<JwtMappingListResponse, JwtMappingFailure> {
    if !user_api_key_has_admin_view(caller) {
        return Err(failure(StatusCode::FORBIDDEN, LIST_FORBIDDEN));
    }
    let store = database(state)?;
    let skip = page.saturating_sub(1).saturating_mul(size);
    let rows = match store.find_many(skip, size).await {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(%error, "the JWT key mapping list failed");
            return Err(failure(StatusCode::INTERNAL_SERVER_ERROR, LIST_FAILED));
        }
    };
    let total_count = match store.count().await {
        Ok(count) => count,
        Err(error) => {
            tracing::warn!(%error, "the JWT key mapping count failed");
            return Err(failure(StatusCode::INTERNAL_SERVER_ERROR, LIST_FAILED));
        }
    };
    let mappings = rows.iter().map(JwtMappingResponse::from).collect();
    let total_pages = if size <= 0 {
        0
    } else {
        total_count
            .saturating_add(size.saturating_sub(1))
            .checked_div(size)
            .unwrap_or_default()
    };
    Ok(JwtMappingListResponse {
        mappings,
        total_count,
        current_page: page,
        total_pages,
    })
}

pub async fn info_mapping(
    state: &JwtMappingState,
    caller: &UserAPIKeyAuth,
    id: &str,
) -> Result<JwtMappingResponse, JwtMappingFailure> {
    if !user_api_key_has_admin_view(caller) {
        return Err(failure(StatusCode::FORBIDDEN, INFO_FORBIDDEN));
    }
    let store = database(state)?;
    match store.find_unique(id).await {
        Ok(Some(row)) => Ok(JwtMappingResponse::from(&row)),
        Ok(None) => Err(failure(StatusCode::NOT_FOUND, MAPPING_NOT_FOUND)),
        Err(error) => {
            tracing::warn!(%error, "the JWT key mapping info read failed");
            Err(failure(StatusCode::INTERNAL_SERVER_ERROR, INFO_FAILED))
        }
    }
}
