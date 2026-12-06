use axum::Json;
use axum::extract::{Extension, State};
use betterlite_models::cloudzero_endpoints::CloudZeroInitResponse;
use betterlite_server_base::auth_context::AuthContext;

use super::auth::{caller_principal, require_proxy_admin};
use super::error::CloudZeroRoutesError;
use super::state::CloudZeroRoutesState;

pub(crate) async fn delete_settings(
    State(state): State<CloudZeroRoutesState>,
    caller: Option<Extension<AuthContext>>,
) -> Result<Json<CloudZeroInitResponse>, CloudZeroRoutesError> {
    let principal = caller_principal(caller)?;
    require_proxy_admin(&principal)?;
    let backend = state
        .backend
        .as_deref()
        .ok_or(CloudZeroRoutesError::DatabaseMissing)?;
    let deleted = backend
        .delete_settings()
        .await
        .map_err(|error| CloudZeroRoutesError::store(error, "delete CloudZero settings"))?;
    if !deleted {
        return Err(CloudZeroRoutesError::DeleteMissing);
    }
    Ok(Json(CloudZeroInitResponse {
        message: String::from("CloudZero settings deleted successfully"),
        status: String::from("success"),
    }))
}
