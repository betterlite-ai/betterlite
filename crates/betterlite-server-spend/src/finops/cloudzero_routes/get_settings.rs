use super::prelude::*;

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
