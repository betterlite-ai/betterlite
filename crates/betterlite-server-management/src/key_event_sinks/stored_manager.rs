use std::sync::Arc;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_pyhost::json_values::{JsonObject, JsonValue};
use betterlite_secret_managers::secret_contracts::options::{
    DeleteOptions, SecretOptions, SecretRotation, SecretWrite,
};
use betterlite_secret_managers::secret_contracts::stored_keys::error::StoredKeyError;
use betterlite_secret_managers::secret_contracts::stored_keys::{StoredKeyMap, StoredKeyWriter};
use betterlite_secret_managers::secret_contracts::{
    BaseSecretManager, RotationError, SecretFuture,
};
use secrecy::SecretString;

use super::team_params::TeamSecretSettings;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum StoredKeyParamsError {
    #[error("the secret manager settings must be a JSON object")]
    NotObject,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StoredKeyParams(pub StoredKeyMap);

fn json_value(value: JsonData) -> JsonValue {
    match value {
        JsonData::Null => JsonValue::Null,
        JsonData::Bool(flag) => JsonValue::Bool(flag),
        JsonData::Number(number) => JsonValue::Number(number),
        JsonData::String(text) => JsonValue::String(text),
        JsonData::Array(items) => JsonValue::Array(items.into_iter().map(json_value).collect()),
        JsonData::Object(entries) => {
            let mut map = JsonObject::new();
            for (name, item) in entries {
                drop(map.insert(name, json_value(item)));
            }
            JsonValue::Object(map)
        }
    }
}

impl TryFrom<JsonData> for StoredKeyParams {
    type Error = StoredKeyParamsError;

    fn try_from(value: JsonData) -> Result<Self, Self::Error> {
        let JsonData::Object(entries) = value else {
            return Err(StoredKeyParamsError::NotObject);
        };
        let mut map = JsonObject::new();
        for (name, item) in entries {
            drop(map.insert(name, json_value(item)));
        }
        Ok(Self(map))
    }
}

impl TryFrom<TeamSecretSettings> for StoredKeyParams {
    type Error = StoredKeyParamsError;

    fn try_from(settings: TeamSecretSettings) -> Result<Self, Self::Error> {
        Self::try_from(JsonData::Object(settings))
    }
}

pub struct StoredKeyManager {
    pub writer: Arc<dyn StoredKeyWriter>,
}

impl BaseSecretManager for StoredKeyManager {
    type Params = StoredKeyParams;
    type Response = StoredKeyMap;
    type Error = StoredKeyError;

    fn async_read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        options: SecretOptions<'borrowed, StoredKeyParams>,
    ) -> SecretFuture<'borrowed, Option<SecretString>, StoredKeyError> {
        Box::pin(async move {
            self.writer
                .async_read_secret(
                    secret_name,
                    SecretOptions {
                        optional_params: options.optional_params.map(|params| &params.0),
                        timeout: options.timeout,
                    },
                )
                .await
        })
    }

    fn sync_read_secret(
        &self,
        _secret_name: &str,
        _options: SecretOptions<'_, StoredKeyParams>,
    ) -> Result<Option<SecretString>, StoredKeyError> {
        Err(StoredKeyError::SyncRead)
    }

    fn async_write_secret<'borrowed>(
        &'borrowed self,
        write: SecretWrite<'borrowed, StoredKeyParams>,
    ) -> SecretFuture<'borrowed, StoredKeyMap, StoredKeyError> {
        Box::pin(async move {
            self.writer
                .async_write_secret(SecretWrite {
                    secret_name: write.secret_name,
                    secret_value: write.secret_value,
                    description: write.description,
                    options: SecretOptions {
                        optional_params: write.options.optional_params.map(|params| &params.0),
                        timeout: write.options.timeout,
                    },
                    tags: write.tags,
                })
                .await
        })
    }

    fn async_delete_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        options: DeleteOptions<'borrowed, StoredKeyParams>,
    ) -> SecretFuture<'borrowed, StoredKeyMap, StoredKeyError> {
        Box::pin(async move {
            self.writer
                .async_delete_secret(
                    secret_name,
                    DeleteOptions {
                        recovery_window_in_days: options.recovery_window_in_days,
                        operation: SecretOptions {
                            optional_params: options
                                .operation
                                .optional_params
                                .map(|params| &params.0),
                            timeout: options.operation.timeout,
                        },
                    },
                )
                .await
        })
    }

    fn async_rotate_secret<'borrowed>(
        &'borrowed self,
        rotation: SecretRotation<'borrowed, StoredKeyParams>,
    ) -> SecretFuture<'borrowed, StoredKeyMap, RotationError<StoredKeyError>> {
        Box::pin(async move {
            self.writer
                .async_rotate_secret(SecretRotation {
                    current_secret_name: rotation.current_secret_name,
                    new_secret_name: rotation.new_secret_name,
                    new_secret_value: rotation.new_secret_value,
                    options: SecretOptions {
                        optional_params: rotation.options.optional_params.map(|params| &params.0),
                        timeout: rotation.options.timeout,
                    },
                })
                .await
        })
    }
}
