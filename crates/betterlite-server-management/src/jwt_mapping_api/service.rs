use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_auth::auth_key_lookup::jwt::jwt_key_mapping_cache_key;
use betterlite_auth::auth_key_lookup::key_identity;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::user_roles::UserRole;
use uuid::Uuid;

use super::cache::JwtMappingCache;
use super::error::{JwtMappingFailure, JwtMappingStoreError};
use super::store::JwtMappingStore;
use super::token_hash::{token_hash_for_create, token_hash_for_update};
use super::types::{
    CreateJwtMapping, CreateJwtMappingRequest, DeleteJwtMappingRequest, JwtMappingChange,
    JwtMappingDeleteResponse, JwtMappingResponse, JwtMappingRow, UpdateJwtMappingRequest,
};

pub mod read;

pub const CREATE_FORBIDDEN: &str = "Only proxy admins can create JWT key mappings";
pub const UPDATE_FORBIDDEN: &str = "Only proxy admins can update JWT key mappings";
pub const DELETE_FORBIDDEN: &str = "Only proxy admins can delete JWT key mappings";
pub const LIST_FORBIDDEN: &str = "Only proxy admins can list JWT key mappings";
pub const INFO_FORBIDDEN: &str = "Only proxy admins can get JWT key mapping info";
pub const DATABASE_MISSING: &str = "Database not connected";
pub const MAPPING_NOT_FOUND: &str = "Mapping not found";
pub const FOREIGN_KEY_DETAIL: &str = "The provided key does not match an existing virtual key.";
pub const CREATE_FAILED: &str = "Failed to create JWT key mapping.";
pub const UPDATE_FAILED: &str = "Failed to update JWT key mapping.";
pub const DELETE_FAILED: &str = "Failed to delete JWT key mapping.";
pub const LIST_FAILED: &str = "Failed to list JWT key mappings.";
pub const INFO_FAILED: &str = "Failed to get JWT key mapping info.";
pub const UPDATE_DUPLICATE: &str = "A mapping with those claim values already exists.";

pub struct JwtMappingState {
    pub store: Option<Arc<dyn JwtMappingStore>>,
    pub cache: Option<Arc<dyn JwtMappingCache>>,
}

pub(crate) fn failure(status: StatusCode, detail: &str) -> JwtMappingFailure {
    JwtMappingFailure {
        status,
        detail: detail.to_owned(),
    }
}

pub(crate) fn database(
    state: &JwtMappingState,
) -> Result<&Arc<dyn JwtMappingStore>, JwtMappingFailure> {
    let Some(store) = state.store.as_ref() else {
        return Err(failure(StatusCode::INTERNAL_SERVER_ERROR, DATABASE_MISSING));
    };
    Ok(store)
}

async fn evict(
    state: &JwtMappingState,
    cache_keys: &[String],
    detail: &str,
) -> Result<(), JwtMappingFailure> {
    let Some(cache) = state.cache.as_ref() else {
        return Ok(());
    };
    match cache.evict(cache_keys).await {
        Ok(()) => Ok(()),
        Err(error) => {
            tracing::warn!(%error, "the JWT key mapping eviction failed");
            Err(failure(StatusCode::INTERNAL_SERVER_ERROR, detail))
        }
    }
}

fn create_store_failure(
    request: &CreateJwtMappingRequest,
    error: &JwtMappingStoreError,
) -> JwtMappingFailure {
    match error {
        JwtMappingStoreError::Unique(_) => {
            let issuer = request.jwt_issuer.as_deref().unwrap_or("None");
            let detail = format!(
                "A mapping for claim '{}' = '{}' already exists for issuer '{}'.",
                request.jwt_claim_name, request.jwt_claim_value, issuer
            );
            failure(StatusCode::CONFLICT, &detail)
        }
        JwtMappingStoreError::ForeignKey(_) => failure(StatusCode::BAD_REQUEST, FOREIGN_KEY_DETAIL),
        JwtMappingStoreError::Database(_) | JwtMappingStoreError::Row(_) => {
            failure(StatusCode::INTERNAL_SERVER_ERROR, CREATE_FAILED)
        }
    }
}

fn update_store_failure(error: &JwtMappingStoreError) -> JwtMappingFailure {
    match error {
        JwtMappingStoreError::Unique(_) => failure(StatusCode::CONFLICT, UPDATE_DUPLICATE),
        JwtMappingStoreError::ForeignKey(_) => failure(StatusCode::BAD_REQUEST, FOREIGN_KEY_DETAIL),
        JwtMappingStoreError::Database(_) | JwtMappingStoreError::Row(_) => {
            failure(StatusCode::INTERNAL_SERVER_ERROR, UPDATE_FAILED)
        }
    }
}

fn is_proxy_admin(caller: &UserAPIKeyAuth) -> bool {
    key_identity(caller).user_role == Some(UserRole::ProxyAdmin)
}

pub async fn create_mapping(
    state: &JwtMappingState,
    caller: &UserAPIKeyAuth,
    request: &CreateJwtMappingRequest,
) -> Result<JwtMappingResponse, JwtMappingFailure> {
    let identity = key_identity(caller);
    if !is_proxy_admin(caller) {
        return Err(failure(StatusCode::FORBIDDEN, CREATE_FORBIDDEN));
    }
    let store = database(state)?;
    let token = token_hash_for_create(request.key.as_deref(), request.token.as_deref())?;
    let new = CreateJwtMapping {
        id: Uuid::new_v4().to_string(),
        jwt_issuer: request.jwt_issuer.clone().unwrap_or_default(),
        jwt_claim_name: request.jwt_claim_name.clone(),
        jwt_claim_value: request.jwt_claim_value.clone(),
        token,
        description: request.description.clone(),
        created_by: identity.user_id.clone(),
        updated_by: identity.user_id.clone(),
    };
    let created = match store.create(new).await {
        Ok(created) => created,
        Err(error) => return Err(create_store_failure(request, &error)),
    };
    let cache_key = jwt_key_mapping_cache_key(
        &request.jwt_claim_name,
        &request.jwt_claim_value,
        request.jwt_issuer.as_deref(),
    );
    evict(state, &[cache_key], CREATE_FAILED).await?;
    Ok(JwtMappingResponse::from(&created))
}

pub async fn update_mapping(
    state: &JwtMappingState,
    caller: &UserAPIKeyAuth,
    request: &UpdateJwtMappingRequest,
) -> Result<JwtMappingResponse, JwtMappingFailure> {
    let identity = key_identity(caller);
    if !is_proxy_admin(caller) {
        return Err(failure(StatusCode::FORBIDDEN, UPDATE_FORBIDDEN));
    }
    let store = database(state)?;
    let token = token_hash_for_update(request.key.as_deref(), request.token.as_deref())?;
    let jwt_issuer = match &request.jwt_issuer {
        None => None,
        Some(None) => Some(String::new()),
        Some(Some(value)) => Some(value.clone()),
    };
    let change = JwtMappingChange {
        jwt_issuer,
        description: request.description.clone(),
        is_active: request.is_active,
        token,
        updated_by: identity.user_id.clone(),
    };
    let old = match store.find_unique(&request.id).await {
        Ok(Some(old)) => old,
        Ok(None) => return Err(failure(StatusCode::NOT_FOUND, MAPPING_NOT_FOUND)),
        Err(error) => return Err(update_store_failure(&error)),
    };
    let updated = match store.update(&request.id, change).await {
        Ok(Some(updated)) => updated,
        Ok(None) => return Err(failure(StatusCode::NOT_FOUND, MAPPING_NOT_FOUND)),
        Err(error) => return Err(update_store_failure(&error)),
    };
    evict_updated_mapping(state, &old, &updated).await?;
    Ok(JwtMappingResponse::from(&updated))
}

async fn evict_updated_mapping(
    state: &JwtMappingState,
    old: &JwtMappingRow,
    updated: &JwtMappingRow,
) -> Result<(), JwtMappingFailure> {
    let old_key = jwt_key_mapping_cache_key(
        &old.jwt_claim_name,
        &old.jwt_claim_value,
        Some(&old.jwt_issuer),
    );
    let new_key = jwt_key_mapping_cache_key(
        &updated.jwt_claim_name,
        &updated.jwt_claim_value,
        Some(&updated.jwt_issuer),
    );
    if old_key == new_key {
        return evict(state, &[old_key], UPDATE_FAILED).await;
    }
    evict(state, &[old_key, new_key], UPDATE_FAILED).await
}

pub async fn delete_mapping(
    state: &JwtMappingState,
    caller: &UserAPIKeyAuth,
    request: &DeleteJwtMappingRequest,
) -> Result<JwtMappingDeleteResponse, JwtMappingFailure> {
    if !is_proxy_admin(caller) {
        return Err(failure(StatusCode::FORBIDDEN, DELETE_FORBIDDEN));
    }
    let store = database(state)?;
    let old = match store.find_unique(&request.id).await {
        Ok(Some(old)) => old,
        Ok(None) => return Err(failure(StatusCode::NOT_FOUND, MAPPING_NOT_FOUND)),
        Err(error) => {
            tracing::warn!(%error, "the JWT key mapping read failed");
            return Err(failure(StatusCode::INTERNAL_SERVER_ERROR, DELETE_FAILED));
        }
    };
    if let Err(error) = store.delete(&request.id).await {
        tracing::warn!(%error, "the JWT key mapping delete failed");
        return Err(failure(StatusCode::INTERNAL_SERVER_ERROR, DELETE_FAILED));
    }
    let cache_key = jwt_key_mapping_cache_key(
        &old.jwt_claim_name,
        &old.jwt_claim_value,
        Some(&old.jwt_issuer),
    );
    evict(state, &[cache_key], DELETE_FAILED).await?;
    Ok(JwtMappingDeleteResponse { status: "success" })
}
