use axum::Json;
use axum::extract::{Extension, State};
use betterlite_models::cloudzero_endpoints::CloudZeroSettingsView;
use betterlite_server_base::auth_context::AuthContext;

use super::auth::{caller_principal, require_admin_view};
use super::error::CloudZeroRoutesError;
use super::response::settings_view;
use super::state::CloudZeroRoutesState;

pub(crate) async fn get_settings(
    State(state): State<CloudZeroRoutesState>,
    caller: Option<Extension<AuthContext>>,
) -> Result<Json<CloudZeroSettingsView>, CloudZeroRoutesError> {
    let principal = caller_principal(caller)?;
    require_admin_view(&principal)?;
    let backend = state
        .backend
        .as_deref()
        .ok_or(CloudZeroRoutesError::DatabaseMissing)?;
    let settings = backend
        .read_settings()
        .await
        .map_err(|error| CloudZeroRoutesError::store(error, "retrieve CloudZero settings"))?;
    Ok(Json(settings_view(settings.as_ref())))
}
