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
    let Some(stored) = metadata else {
        return Ok(Json::Object(IndexMap::new()));
    };
    let value =
        serde_json::to_value(stored).map_err(|source| TeamLoggingError::Metadata { source })?;
    serde_json::from_value(value).map_err(|source| TeamLoggingError::Metadata { source })
}

// disable_team_logging's rewrite: the callback slots reset, logging cleared, then callback_vars encrypted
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
    let stored_settings = metadata
        .get(CALLBACK_SETTINGS_KEY)
        .map_or_else(|| Json::Object(IndexMap::new()), Clone::clone);
    let mut callback_settings = TeamCallbackMetadata::from_value(&stored_settings)
        .map_err(|source| TeamCallbackError::CallbackSettings { source })?;
    callback_settings.success_callback = Vec::new();
    callback_settings.failure_callback = Vec::new();
    let settings_json = serde_json::to_value(&callback_settings)
        .map_err(|source| TeamLoggingError::Metadata { source })?;
    let settings_value: Json = serde_json::from_value(settings_json)
        .map_err(|source| TeamLoggingError::Metadata { source })?;
    metadata.insert(CALLBACK_SETTINGS_KEY.to_owned(), settings_value);
    metadata.insert(LOGGING_KEY.to_owned(), Json::List(Vec::new()));
    let plain = serde_json::to_value(Json::Object(metadata))
        .map_err(|source| TeamLoggingError::Metadata { source })?;
    let encrypted = transform_callback_vars(&plain, &Transform::Encrypt(cipher));
    serde_json::from_value(encrypted).map_err(|source| TeamLoggingError::Metadata { source })
}
