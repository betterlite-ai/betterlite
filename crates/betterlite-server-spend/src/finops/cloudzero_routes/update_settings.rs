use axum::Json;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use betterlite_db::finops::cloudzero_settings::{CloudZeroSettings, CloudZeroSettingsWrite};
use betterlite_models::cloudzero_endpoints::{CloudZeroInitResponse, CloudZeroSettingsUpdate};
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::json_body::decode_body;
use secrecy::ExposeSecret as _;

use super::auth::{caller_principal, require_proxy_admin};
use super::error::CloudZeroRoutesError;
use super::state::CloudZeroRoutesState;

pub(crate) async fn update_settings(
    State(state): State<CloudZeroRoutesState>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Result<Json<CloudZeroInitResponse>, CloudZeroRoutesError> {
    let principal = caller_principal(caller)?;
    let request: CloudZeroSettingsUpdate =
        decode_body(&body).map_err(CloudZeroRoutesError::Validation)?;
    require_proxy_admin(&principal)?;
    if !has_update_field(&request) {
        return Err(CloudZeroRoutesError::NoUpdateFields);
    }
    let backend = state
        .backend
        .as_deref()
        .ok_or(CloudZeroRoutesError::DatabaseMissing)?;
    let current = backend
        .read_settings()
        .await
        .map_err(|error| CloudZeroRoutesError::store(error, "update CloudZero settings"))?;
    let write = merged_settings(current.as_ref(), &request)?;
    backend
        .write_settings(write)
        .await
        .map_err(|error| CloudZeroRoutesError::store(error, "update CloudZero settings"))?;
    Ok(Json(CloudZeroInitResponse {
        message: String::from("CloudZero settings updated successfully"),
        status: String::from("success"),
    }))
}

fn has_update_field(request: &CloudZeroSettingsUpdate) -> bool {
    request
        .api_key
        .as_ref()
        .is_some_and(|key| !key.expose_secret().is_empty())
        || request
            .connection_id
            .as_deref()
            .is_some_and(|value| !value.is_empty())
        || request
            .timezone
            .as_deref()
            .is_some_and(|value| !value.is_empty())
}

// Each field the request supplies wins, and every other field comes from the stored settings.
fn merged_settings(
    current: Option<&CloudZeroSettings>,
    request: &CloudZeroSettingsUpdate,
) -> Result<CloudZeroSettingsWrite, CloudZeroRoutesError> {
    let api_key = request
        .api_key
        .clone()
        .or_else(|| {
            let stored = current?;
            stored.api_key.clone()
        })
        .ok_or(CloudZeroRoutesError::SettingsMissing)?;
    let connection_id = request
        .connection_id
        .clone()
        .or_else(|| {
            let stored = current?;
            stored.connection_id.clone()
        })
        .ok_or(CloudZeroRoutesError::SettingsMissing)?;
    let timezone = request
        .timezone
        .clone()
        .or_else(|| {
            let stored = current?;
            stored.timezone.clone()
        })
        .ok_or(CloudZeroRoutesError::SettingsMissing)?;
    Ok(CloudZeroSettingsWrite {
        api_key,
        connection_id,
        timezone,
    })
}
