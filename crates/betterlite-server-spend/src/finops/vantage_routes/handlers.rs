use axum::Json;
use axum::body::Bytes;
use axum::extract::Extension;
use axum::extract::State;
use betterlite_db::finops::vantage_settings::VantageSettings;
use betterlite_db::finops::vantage_settings::VantageSettingsWrite;
use betterlite_logging::finops::vantage::settings::DEFAULT_BASE_URL;
use betterlite_models::vantage_endpoints::VantageInitRequest;
use betterlite_models::vantage_endpoints::VantageInitResponse;
use betterlite_models::vantage_endpoints::VantageSettingsUpdate;
use betterlite_models::vantage_endpoints::VantageSettingsView;
use betterlite_redact::structured::SensitiveDataMasker;
use betterlite_server_base::auth_context::AuthContext;
use secrecy::ExposeSecret as _;

use super::VantageRoutesState;
use super::auth;
use super::body::decode;
use super::error::DELETE_FAILED;
use super::error::INITIALIZE_FAILED;
use super::error::RETRIEVE_FAILED;
use super::error::UPDATE_FAILED;
use super::error::VantageRoutesError;
use crate::finops::vantage::store::VantageCallbackList;

const CONFIGURED_STATUS: &str = "configured";
const SUCCESS_STATUS: &str = "success";
const UPDATED_MESSAGE: &str = "Vantage settings updated successfully";
const INITIALIZED_MESSAGE: &str = "Vantage settings initialized successfully";
const DELETED_MESSAGE: &str = "Vantage settings deleted successfully";

pub(super) async fn get_settings(
    State(state): State<VantageRoutesState>,
    caller: Option<Extension<AuthContext>>,
) -> Result<Json<VantageSettingsView>, VantageRoutesError> {
    let context = authenticated(caller)?;
    auth::require_admin_view(&context)?;
    let store = state
        .store
        .as_deref()
        .ok_or(VantageRoutesError::DbNotConnected)?;
    let settings = store
        .load()
        .await
        .map_err(|source| VantageRoutesError::store(RETRIEVE_FAILED, source))?;
    Ok(Json(settings_view(settings.as_ref())))
}

pub(super) async fn update_settings(
    State(state): State<VantageRoutesState>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Result<Json<VantageInitResponse>, VantageRoutesError> {
    let context = authenticated(caller)?;
    let request: VantageSettingsUpdate = decode(&body)?;
    auth::require_proxy_admin(&context)?;
    if !has_update_fields(&request) {
        return Err(VantageRoutesError::NoFields);
    }
    let store = state
        .store
        .as_deref()
        .ok_or(VantageRoutesError::DbNotConnected)?;
    let current = store
        .load()
        .await
        .map_err(|source| VantageRoutesError::store(UPDATE_FAILED, source))?;
    let Some(current) = current else {
        return Err(VantageRoutesError::UpdateNotFound);
    };
    let write = merge_update(&request, &current);
    store
        .save(&write)
        .await
        .map_err(|source| VantageRoutesError::store(UPDATE_FAILED, source))?;
    Ok(Json(success_response(UPDATED_MESSAGE)))
}

pub(super) async fn init_settings(
    State(state): State<VantageRoutesState>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Result<Json<VantageInitResponse>, VantageRoutesError> {
    let context = authenticated(caller)?;
    let request: VantageInitRequest = decode(&body)?;
    auth::require_proxy_admin(&context)?;
    let store = state
        .store
        .as_deref()
        .ok_or(VantageRoutesError::DbNotConnected)?;
    let write = VantageSettingsWrite {
        api_key: request.api_key,
        integration_token: request.integration_token,
        base_url: request.base_url,
    };
    store
        .save(&write)
        .await
        .map_err(|source| VantageRoutesError::store(INITIALIZE_FAILED, source))?;
    Ok(Json(success_response(INITIALIZED_MESSAGE)))
}

pub(super) async fn delete_settings(
    State(state): State<VantageRoutesState>,
    caller: Option<Extension<AuthContext>>,
) -> Result<Json<VantageInitResponse>, VantageRoutesError> {
    let context = authenticated(caller)?;
    auth::require_proxy_admin(&context)?;
    let store = state
        .store
        .as_deref()
        .ok_or(VantageRoutesError::DbNotConnected)?;
    let deleted = store
        .delete()
        .await
        .map_err(|source| VantageRoutesError::store(DELETE_FAILED, source))?;
    if !deleted {
        return Err(VantageRoutesError::DeleteNotFound);
    }
    let removed = state
        .loggers
        .remove_from_list(VantageCallbackList::Callbacks);
    tracing::debug!(
        removed,
        "removed the Vantage loggers from the general callback list"
    );
    Ok(Json(success_response(DELETED_MESSAGE)))
}

fn authenticated(
    caller: Option<Extension<AuthContext>>,
) -> Result<AuthContext, VantageRoutesError> {
    caller
        .map(|extension| extension.0)
        .ok_or(VantageRoutesError::Unauthenticated)
}

const fn has_update_fields(request: &VantageSettingsUpdate) -> bool {
    request.api_key.is_some() || request.integration_token.is_some() || request.base_url.is_some()
}

fn merge_update(
    request: &VantageSettingsUpdate,
    current: &VantageSettings,
) -> VantageSettingsWrite {
    VantageSettingsWrite {
        api_key: request
            .api_key
            .clone()
            .or_else(|| current.api_key.clone())
            .unwrap_or_default(),
        integration_token: request
            .integration_token
            .clone()
            .or_else(|| current.integration_token.clone())
            .unwrap_or_default(),
        base_url: request
            .base_url
            .clone()
            .or_else(|| current.base_url.clone())
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_owned()),
    }
}

fn settings_view(settings: Option<&VantageSettings>) -> VantageSettingsView {
    let Some(settings) = settings else {
        return unconfigured_view();
    };
    if settings.api_key.is_none()
        && settings.integration_token.is_none()
        && settings.base_url.is_none()
    {
        return unconfigured_view();
    }
    let masker = SensitiveDataMasker::default();
    VantageSettingsView {
        api_key_masked: settings
            .api_key
            .as_ref()
            .map(|value| masker.mask_value(value.expose_secret())),
        integration_token_masked: settings
            .integration_token
            .as_ref()
            .map(|value| masker.mask_value(value.expose_secret())),
        base_url: settings.base_url.clone(),
        status: Some(CONFIGURED_STATUS.to_owned()),
    }
}

const fn unconfigured_view() -> VantageSettingsView {
    VantageSettingsView {
        api_key_masked: None,
        integration_token_masked: None,
        base_url: None,
        status: None,
    }
}

fn success_response(message: &str) -> VantageInitResponse {
    VantageInitResponse {
        message: message.to_owned(),
        status: SUCCESS_STATUS.to_owned(),
    }
}
