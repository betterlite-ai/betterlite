use secrecy::ExposeSecret as _;

use super::prelude::*;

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
    let response = init_response("CloudZero settings updated successfully");
    Ok(Json(response))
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
        .or_else(|| current.and_then(|settings| settings.api_key.clone()))
        .ok_or(CloudZeroRoutesError::SettingsMissing)?;
    let connection_id = request
        .connection_id
        .clone()
        .or_else(|| current.and_then(|settings| settings.connection_id.clone()))
        .ok_or(CloudZeroRoutesError::SettingsMissing)?;
    let timezone = request
        .timezone
        .clone()
        .or_else(|| current.and_then(|settings| settings.timezone.clone()))
        .ok_or(CloudZeroRoutesError::SettingsMissing)?;
    Ok(CloudZeroSettingsWrite {
        api_key,
        connection_id,
        timezone,
    })
}
