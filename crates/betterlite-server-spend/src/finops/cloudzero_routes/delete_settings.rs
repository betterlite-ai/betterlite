use super::prelude::*;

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
    let response = init_response("CloudZero settings deleted successfully");
    Ok(Json(response))
}
