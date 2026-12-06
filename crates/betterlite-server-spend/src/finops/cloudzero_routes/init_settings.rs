use super::prelude::*;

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
    let response = init_response("CloudZero settings initialized successfully");
    Ok(Json(response))
}
