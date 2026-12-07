use axum::Json;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use betterlite_db::finops::cloudzero_settings::CloudZeroSettingsWrite;
use betterlite_models::cloudzero_endpoints::{CloudZeroInitRequest, CloudZeroInitResponse};
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::json_body::decode_body;

use super::auth::{caller_principal, require_proxy_admin};
use super::backend::CloudZeroStoreError;
use super::error::CloudZeroRoutesError;
use super::state::CloudZeroRoutesState;

pub(crate) async fn init_settings(
    State(state): State<CloudZeroRoutesState>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Result<Json<CloudZeroInitResponse>, CloudZeroRoutesError> {
    let principal = caller_principal(caller)?;
    let request: CloudZeroInitRequest =
        decode_body(&body).map_err(CloudZeroRoutesError::Validation)?;
    require_proxy_admin(&principal)?;
    let Some(backend) = state.backend.as_deref() else {
        return Err(CloudZeroRoutesError::failed(
            "initialize CloudZero settings",
            CloudZeroStoreError::DatabaseMissing,
        ));
    };
    let write = CloudZeroSettingsWrite {
        api_key: request.api_key,
        connection_id: request.connection_id,
        timezone: request.timezone,
    };
    backend
        .write_settings(write)
        .await
        .map_err(|error| CloudZeroRoutesError::failed("initialize CloudZero settings", error))?;
    Ok(Json(CloudZeroInitResponse {
        message: String::from("CloudZero settings initialized successfully"),
        status: String::from("success"),
    }))
}
