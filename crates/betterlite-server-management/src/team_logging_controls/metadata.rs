use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::decisions::Json;
use betterlite_secrets::callback_vars::{Transform, transform_callback_vars};
use betterlite_secrets::secret_codec::diagnostics::SecretDiagnostics;
use betterlite_secrets::secret_codec::{NonceSource, StoredCipher};
use indexmap::IndexMap;

use crate::member_request_contracts::callbacks::TeamCallbackMetadata;
use crate::team_callback_policy::error::TeamCallbackError;
use crate::team_callback_policy::redaction::{CALLBACK_SETTINGS_KEY, LOGGING_KEY};
use crate::team_logging_controls::error::TeamLoggingError;

// _existing_team.metadata: LiteLLM's model validator json.loads the JSON string, so a stored team carries an object
pub fn stored_metadata(
    metadata: Option<&BTreeMap<String, JsonData>>,
) -> Result<Json, TeamLoggingError> {
    let Some(metadata) = metadata else {
        return Ok(Json::Object(IndexMap::new()));
    };
    let value =
        serde_json::to_value(metadata).map_err(|source| TeamLoggingError::Metadata { source })?;
    serde_json::from_value(value).map_err(|source| TeamLoggingError::Metadata { source })
}

// disable_team_logging's metadata rewrite: TeamCallbackMetadata(**callback_settings), both callback slots reset,
// the object written back over callback_settings, logging cleared, then encrypt_callback_vars before serialization.
pub fn disable_callbacks<N, D>(
    before: &Json,
    cipher: &StoredCipher<N, D>,
) -> Result<Json, TeamLoggingError>
where
    N: NonceSource,
    D: SecretDiagnostics,
{
    let Json::Object(mut metadata) = before.clone() else {
        return Err(TeamLoggingError::NotMetadataObject);
    };
    let settings = match metadata.get(CALLBACK_SETTINGS_KEY) {
        None => Json::Object(IndexMap::new()),
        Some(raw) => raw.clone(),
    };
    let mut settings = TeamCallbackMetadata::from_value(&settings)
        .map_err(|source| TeamCallbackError::CallbackSettings { source })?;
    settings.success_callback = Vec::new();
    settings.failure_callback = Vec::new();
    let dumped =
        serde_json::to_value(&settings).map_err(|source| TeamLoggingError::Metadata { source })?;
    let dumped: Json =
        serde_json::from_value(dumped).map_err(|source| TeamLoggingError::Metadata { source })?;
    metadata.insert(CALLBACK_SETTINGS_KEY.to_owned(), dumped);
    metadata.insert(LOGGING_KEY.to_owned(), Json::List(Vec::new()));
    let plain = serde_json::to_value(Json::Object(metadata))
        .map_err(|source| TeamLoggingError::Metadata { source })?;
    let encrypted = transform_callback_vars(&plain, &Transform::Encrypt(cipher));
    serde_json::from_value(encrypted).map_err(|source| TeamLoggingError::Metadata { source })
}
