use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_auth::auth_key_lookup::jwt::jwt_key_mapping_cache_key;
use betterlite_auth::auth_key_lookup::{KeyIdentity, key_identity};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::user_roles::UserRole;
use uuid::Uuid;

use super::cache::JwtMappingCache;
use super::error::{JwtMappingFailure, JwtMappingStoreError};
use super::store::JwtMappingStore;
use super::token_hash::{token_hash_for_create, token_hash_for_update};
use super::types::{
    CreateJwtMapping, CreateJwtMappingRequest, DeleteJwtMappingRequest, JwtMappingChange,
    JwtMappingDeleteResponse, JwtMappingResponse, JwtMappingRow, Nullable, UpdateJwtMappingRequest,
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

fn require_admin(caller: &UserAPIKeyAuth, detail: &'static str) -> Result<(), JwtMappingFailure> {
    if key_identity(caller).user_role == Some(UserRole::ProxyAdmin) {
        return Ok(());
    }
    Err(failure(StatusCode::FORBIDDEN, detail))
}

fn prepare<'state>(
    state: &'state JwtMappingState,
    caller: &UserAPIKeyAuth,
    detail: &'static str,
) -> Result<(&'state Arc<dyn JwtMappingStore>, KeyIdentity), JwtMappingFailure> {
    require_admin(caller, detail)?;
    let store = database(state)?;
    Ok((store, key_identity(caller)))
}

fn store_failure(error: &JwtMappingStoreError, unique: &str, failed: &str) -> JwtMappingFailure {
    match error {
        JwtMappingStoreError::Unique(_) => failure(StatusCode::CONFLICT, unique),
        JwtMappingStoreError::ForeignKey(_) => failure(StatusCode::BAD_REQUEST, FOREIGN_KEY_DETAIL),
        JwtMappingStoreError::Database(_) | JwtMappingStoreError::Row(_) => {
            failure(StatusCode::INTERNAL_SERVER_ERROR, failed)
        }
    }
}

async fn create_row(
    store: &Arc<dyn JwtMappingStore>,
    new: CreateJwtMapping,
    request: &CreateJwtMappingRequest,
) -> Result<JwtMappingRow, JwtMappingFailure> {
    match store.create(new).await {
        Ok(created) => Ok(created),
        Err(error) => {
            let issuer = request.jwt_issuer.as_deref().unwrap_or("None");
            let unique = format!(
                "A mapping for claim '{}' = '{}' already exists for issuer '{}'.",
                request.jwt_claim_name, request.jwt_claim_value, issuer
            );
            Err(store_failure(&error, &unique, CREATE_FAILED))
        }
    }
}

fn new_mapping(
    request: &CreateJwtMappingRequest,
    token: String,
    identity: &KeyIdentity,
) -> CreateJwtMapping {
    CreateJwtMapping {
        id: Uuid::new_v4().to_string(),
        jwt_issuer: request.jwt_issuer.clone().unwrap_or_default(),
        jwt_claim_name: request.jwt_claim_name.clone(),
        jwt_claim_value: request.jwt_claim_value.clone(),
        token,
        description: request.description.clone(),
        created_by: identity.user_id.clone(),
        updated_by: identity.user_id.clone(),
    }
}

fn settled(
    result: Result<Option<JwtMappingRow>, JwtMappingStoreError>,
) -> Result<JwtMappingRow, JwtMappingFailure> {
    match result {
        Ok(Some(row)) => Ok(row),
        Ok(None) => Err(failure(StatusCode::NOT_FOUND, MAPPING_NOT_FOUND)),
        Err(error) => Err(store_failure(&error, UPDATE_DUPLICATE, UPDATE_FAILED)),
    }
}

fn issuer_change(issuer: Option<&Nullable<String>>) -> Option<String> {
    issuer.map(|patch| match patch {
        Nullable::Null => String::new(),
        Nullable::Value(value) => value.clone(),
    })
}

async fn finish(
    state: &JwtMappingState,
    cache_keys: &[String],
    row: &JwtMappingRow,
    detail: &'static str,
) -> Result<JwtMappingResponse, JwtMappingFailure> {
    evict(state, cache_keys, detail).await?;
    Ok(JwtMappingResponse::from(row))
}

async fn created_response(
    state: &JwtMappingState,
    request: &CreateJwtMappingRequest,
    created: &JwtMappingRow,
) -> Result<JwtMappingResponse, JwtMappingFailure> {
    let cache_key = jwt_key_mapping_cache_key(
        &request.jwt_claim_name,
        &request.jwt_claim_value,
        request.jwt_issuer.as_deref(),
    );
    finish(state, &[cache_key], created, CREATE_FAILED).await
}

pub async fn create_mapping(
    state: &JwtMappingState,
    caller: &UserAPIKeyAuth,
    request: &CreateJwtMappingRequest,
) -> Result<JwtMappingResponse, JwtMappingFailure> {
    let (store, identity) = prepare(state, caller, CREATE_FORBIDDEN)?;
    let new = new_mapping(
        request,
        token_hash_for_create(request.key.as_ref(), request.token.as_deref())?,
        &identity,
    );
    let created = create_row(store, new, request).await?;
    created_response(state, request, &created).await
}

pub async fn update_mapping(
    state: &JwtMappingState,
    caller: &UserAPIKeyAuth,
    request: &UpdateJwtMappingRequest,
) -> Result<JwtMappingResponse, JwtMappingFailure> {
    let (store, identity) = prepare(state, caller, UPDATE_FORBIDDEN)?;
    let token = token_hash_for_update(request.key.as_ref(), request.token.as_deref())?;
    let change = JwtMappingChange {
        jwt_issuer: issuer_change(request.jwt_issuer.as_ref()),
        description: request.description.as_ref().map(Nullable::to_option),
        is_active: request.is_active.as_ref().map(Nullable::to_option),
        token,
        updated_by: identity.user_id.clone(),
    };
    let old = settled(store.find_unique(&request.id).await)?;
    let updated = settled(store.update(&request.id, change).await)?;
    let keys = updated_cache_keys(&old, &updated);
    finish(state, &keys, &updated, UPDATE_FAILED).await
}

fn updated_cache_keys(old: &JwtMappingRow, updated: &JwtMappingRow) -> Vec<String> {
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
        return vec![old_key];
    }
    vec![old_key, new_key]
}

pub async fn delete_mapping(
    state: &JwtMappingState,
    caller: &UserAPIKeyAuth,
    request: &DeleteJwtMappingRequest,
) -> Result<JwtMappingDeleteResponse, JwtMappingFailure> {
    require_admin(caller, DELETE_FORBIDDEN)?;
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
