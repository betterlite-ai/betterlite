use std::convert::Infallible;

use betterlite_pyhost::json_values::{JsonObject, JsonValue};
use secrecy::{ExposeSecret as _, SecretString};
use serde::de::DeserializeOwned;

use super::BaseSecretManager;
use super::RotationError;
use super::SecretFuture;
use super::options::{DeleteOptions, SecretOptions, SecretRotation, SecretWrite};
use crate::cyberark::CyberArkSecretManager;
use crate::cyberark::operation::{OperationStatus, SecretOperation};
use crate::cyberark::transport::ConjurTransport;
use crate::vault::HashicorpSecretManager;
use crate::vault::target::VaultSecretParams;
use crate::vault::transport::VaultTransport;
use crate::vault_secret_operations::result::VaultOperationResult;
use error::StoredKeyError;

mod aws_params;
pub mod error;
mod tests;

pub type StoredKeyMap = JsonObject;

pub trait StoredKeyWriter: Send + Sync {
    fn async_read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        options: SecretOptions<'borrowed, StoredKeyMap>,
    ) -> SecretFuture<'borrowed, Option<SecretString>, StoredKeyError>;

    fn async_write_secret<'borrowed>(
        &'borrowed self,
        write: SecretWrite<'borrowed, StoredKeyMap>,
    ) -> SecretFuture<'borrowed, StoredKeyMap, StoredKeyError>;

    fn async_delete_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        options: DeleteOptions<'borrowed, StoredKeyMap>,
    ) -> SecretFuture<'borrowed, StoredKeyMap, StoredKeyError>;

    fn async_rotate_secret<'borrowed>(
        &'borrowed self,
        rotation: SecretRotation<'borrowed, StoredKeyMap>,
    ) -> SecretFuture<'borrowed, StoredKeyMap, RotationError<StoredKeyError>>;
}

pub fn deserialize_params<P>(params: Option<&StoredKeyMap>) -> Result<Option<P>, StoredKeyError>
where
    P: DeserializeOwned,
{
    params
        .map(|map| serde_json::from_value::<P>(JsonValue::Object(map.clone())))
        .transpose()
        .map_err(StoredKeyError::Params)
}

pub fn parse_response_map(body: &SecretString) -> Result<StoredKeyMap, StoredKeyError> {
    serde_json::from_str::<StoredKeyMap>(body.expose_secret()).map_err(StoredKeyError::Response)
}

fn operation_map(operation: SecretOperation) -> StoredKeyMap {
    let status = match operation.status {
        OperationStatus::Success => "success",
        OperationStatus::Error => "error",
        OperationStatus::NotSupported => "not_supported",
    };
    let mut map = StoredKeyMap::new();
    drop(map.insert("status".to_owned(), JsonValue::String(status.to_owned())));
    drop(map.insert("message".to_owned(), JsonValue::String(operation.message)));
    map
}

fn vault_outcome(result: VaultOperationResult) -> Result<StoredKeyMap, StoredKeyError> {
    match result {
        VaultOperationResult::Response(response) => parse_response_map(&response.body),
        VaultOperationResult::Status(operation) => Ok(operation_map(operation)),
    }
}

const fn infallible_rotation(error: RotationError<Infallible>) -> RotationError<StoredKeyError> {
    match error {
        RotationError::CurrentSecretNotFound => RotationError::CurrentSecretNotFound,
        RotationError::NewSecretNotVerified => RotationError::NewSecretNotVerified,
        RotationError::SameName => RotationError::SameName,
        RotationError::Operation { source } => match source {},
    }
}

impl<T: VaultTransport> StoredKeyWriter for HashicorpSecretManager<T> {
    fn async_read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        options: SecretOptions<'borrowed, StoredKeyMap>,
    ) -> SecretFuture<'borrowed, Option<SecretString>, StoredKeyError> {
        Box::pin(async move {
            let params = deserialize_params::<VaultSecretParams>(options.optional_params)?;
            let request = SecretOptions {
                optional_params: params.as_ref(),
                timeout: options.timeout,
            };
            let outcome =
                <Self as BaseSecretManager>::async_read_secret(self, secret_name, request).await;
            match outcome {
                Ok(value) => Ok(value),
                Err(never) => match never {},
            }
        })
    }

    fn async_write_secret<'borrowed>(
        &'borrowed self,
        write: SecretWrite<'borrowed, StoredKeyMap>,
    ) -> SecretFuture<'borrowed, StoredKeyMap, StoredKeyError> {
        Box::pin(async move {
            let params = deserialize_params::<VaultSecretParams>(write.options.optional_params)?;
            let request = SecretWrite {
                secret_name: write.secret_name,
                secret_value: write.secret_value,
                description: write.description,
                options: SecretOptions {
                    optional_params: params.as_ref(),
                    timeout: write.options.timeout,
                },
                tags: write.tags,
            };
            let outcome = <Self as BaseSecretManager>::async_write_secret(self, request).await;
            match outcome {
                Ok(result) => vault_outcome(result),
                Err(never) => match never {},
            }
        })
    }

    fn async_delete_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        options: DeleteOptions<'borrowed, StoredKeyMap>,
    ) -> SecretFuture<'borrowed, StoredKeyMap, StoredKeyError> {
        Box::pin(async move {
            let params =
                deserialize_params::<VaultSecretParams>(options.operation.optional_params)?;
            let request = DeleteOptions {
                recovery_window_in_days: options.recovery_window_in_days,
                operation: SecretOptions {
                    optional_params: params.as_ref(),
                    timeout: options.operation.timeout,
                },
            };
            let outcome =
                <Self as BaseSecretManager>::async_delete_secret(self, secret_name, request).await;
            match outcome {
                Ok(result) => vault_outcome(result),
                Err(never) => match never {},
            }
        })
    }

    fn async_rotate_secret<'borrowed>(
        &'borrowed self,
        rotation: SecretRotation<'borrowed, StoredKeyMap>,
    ) -> SecretFuture<'borrowed, StoredKeyMap, RotationError<StoredKeyError>> {
        Box::pin(async move {
            let params = deserialize_params::<VaultSecretParams>(rotation.options.optional_params)
                .map_err(|source| RotationError::Operation { source })?;
            let request = SecretRotation {
                current_secret_name: rotation.current_secret_name,
                new_secret_name: rotation.new_secret_name,
                new_secret_value: rotation.new_secret_value,
                options: SecretOptions {
                    optional_params: params.as_ref(),
                    timeout: rotation.options.timeout,
                },
            };
            let outcome = <Self as BaseSecretManager>::async_rotate_secret(self, request).await;
            match outcome {
                Ok(result) => {
                    vault_outcome(result).map_err(|source| RotationError::Operation { source })
                }
                Err(source) => Err(infallible_rotation(source)),
            }
        })
    }
}

impl<T: ConjurTransport> StoredKeyWriter for CyberArkSecretManager<T> {
    fn async_read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        options: SecretOptions<'borrowed, StoredKeyMap>,
    ) -> SecretFuture<'borrowed, Option<SecretString>, StoredKeyError> {
        Box::pin(async move {
            let request = SecretOptions {
                optional_params: None,
                timeout: options.timeout,
            };
            let outcome =
                <Self as BaseSecretManager>::async_read_secret(self, secret_name, request).await;
            match outcome {
                Ok(value) => Ok(value),
                Err(never) => match never {},
            }
        })
    }

    fn async_write_secret<'borrowed>(
        &'borrowed self,
        write: SecretWrite<'borrowed, StoredKeyMap>,
    ) -> SecretFuture<'borrowed, StoredKeyMap, StoredKeyError> {
        Box::pin(async move {
            let request = SecretWrite {
                secret_name: write.secret_name,
                secret_value: write.secret_value,
                description: write.description,
                options: SecretOptions {
                    optional_params: None,
                    timeout: write.options.timeout,
                },
                tags: write.tags,
            };
            let outcome = <Self as BaseSecretManager>::async_write_secret(self, request).await;
            match outcome {
                Ok(operation) => Ok(operation_map(operation)),
                Err(never) => match never {},
            }
        })
    }

    fn async_delete_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        options: DeleteOptions<'borrowed, StoredKeyMap>,
    ) -> SecretFuture<'borrowed, StoredKeyMap, StoredKeyError> {
        Box::pin(async move {
            let request = DeleteOptions {
                recovery_window_in_days: options.recovery_window_in_days,
                operation: SecretOptions {
                    optional_params: None,
                    timeout: options.operation.timeout,
                },
            };
            let outcome =
                <Self as BaseSecretManager>::async_delete_secret(self, secret_name, request).await;
            match outcome {
                Ok(operation) => Ok(operation_map(operation)),
                Err(never) => match never {},
            }
        })
    }

    fn async_rotate_secret<'borrowed>(
        &'borrowed self,
        rotation: SecretRotation<'borrowed, StoredKeyMap>,
    ) -> SecretFuture<'borrowed, StoredKeyMap, RotationError<StoredKeyError>> {
        Box::pin(async move {
            let request = SecretRotation {
                current_secret_name: rotation.current_secret_name,
                new_secret_name: rotation.new_secret_name,
                new_secret_value: rotation.new_secret_value,
                options: SecretOptions {
                    optional_params: None,
                    timeout: rotation.options.timeout,
                },
            };
            let outcome = <Self as BaseSecretManager>::async_rotate_secret(self, request).await;
            match outcome {
                Ok(operation) => Ok(operation_map(operation)),
                Err(source) => Err(infallible_rotation(source)),
            }
        })
    }
}
