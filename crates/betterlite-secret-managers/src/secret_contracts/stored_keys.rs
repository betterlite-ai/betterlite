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

pub mod aws_params;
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
        VaultOperationResult::Response(response) => {
            serde_json::from_str::<StoredKeyMap>(response.body.expose_secret())
                .map_err(StoredKeyError::Response)
        }
        VaultOperationResult::Status(operation) => Ok(operation_map(operation)),
    }
}

fn infallible<T>(outcome: Result<T, Infallible>) -> T {
    match outcome {
        Ok(value) => value,
        Err(never) => match never {},
    }
}

const fn infallible_rotation(error: &RotationError<Infallible>) -> RotationError<StoredKeyError> {
    match error {
        RotationError::CurrentSecretNotFound => RotationError::CurrentSecretNotFound,
        RotationError::NewSecretNotVerified => RotationError::NewSecretNotVerified,
        RotationError::SameName => RotationError::SameName,
        RotationError::Operation { .. } => RotationError::CurrentSecretNotFound,
    }
}

trait StoredBackend: BaseSecretManager<Error = Infallible> {
    fn stored_params(params: Option<&StoredKeyMap>)
    -> Result<Option<Self::Params>, StoredKeyError>;
    fn stored_response(response: Self::Response) -> Result<StoredKeyMap, StoredKeyError>;
}

impl<T: VaultTransport> StoredBackend for HashicorpSecretManager<T> {
    fn stored_params(
        params: Option<&StoredKeyMap>,
    ) -> Result<Option<VaultSecretParams>, StoredKeyError> {
        deserialize_params(params)
    }

    fn stored_response(response: VaultOperationResult) -> Result<StoredKeyMap, StoredKeyError> {
        vault_outcome(response)
    }
}

impl<T: ConjurTransport> StoredBackend for CyberArkSecretManager<T> {
    fn stored_params(_params: Option<&StoredKeyMap>) -> Result<Option<()>, StoredKeyError> {
        Ok(None)
    }

    fn stored_response(response: SecretOperation) -> Result<StoredKeyMap, StoredKeyError> {
        Ok(operation_map(response))
    }
}

async fn read_backend<M>(
    manager: &M,
    secret_name: &str,
    options: SecretOptions<'_, StoredKeyMap>,
) -> Result<Option<SecretString>, StoredKeyError>
where
    M: StoredBackend,
    M::Params: Send,
{
    let params = M::stored_params(options.optional_params)?;
    let request = SecretOptions {
        optional_params: params.as_ref(),
        timeout: options.timeout,
    };
    let outcome = <M as BaseSecretManager>::async_read_secret(manager, secret_name, request).await;
    Ok(infallible(outcome))
}

enum Change<'borrowed> {
    Write(SecretWrite<'borrowed, StoredKeyMap>),
    Delete(&'borrowed str, DeleteOptions<'borrowed, StoredKeyMap>),
}

async fn mutate_backend<M>(
    manager: &M,
    mutation: Change<'_>,
) -> Result<StoredKeyMap, StoredKeyError>
where
    M: StoredBackend,
    M::Params: Send,
{
    match mutation {
        Change::Write(write) => {
            let params = M::stored_params(write.options.optional_params)?;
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
            let outcome = <M as BaseSecretManager>::async_write_secret(manager, request).await;
            M::stored_response(infallible(outcome))
        }
        Change::Delete(secret_name, options) => {
            let params = M::stored_params(options.operation.optional_params)?;
            let request = DeleteOptions {
                recovery_window_in_days: options.recovery_window_in_days,
                operation: SecretOptions {
                    optional_params: params.as_ref(),
                    timeout: options.operation.timeout,
                },
            };
            let outcome =
                <M as BaseSecretManager>::async_delete_secret(manager, secret_name, request).await;
            M::stored_response(infallible(outcome))
        }
    }
}

async fn rotate_backend<M>(
    manager: &M,
    rotation: SecretRotation<'_, StoredKeyMap>,
) -> Result<StoredKeyMap, RotationError<StoredKeyError>>
where
    M: StoredBackend,
    M::Params: Send,
{
    let SecretRotation {
        current_secret_name,
        new_secret_name,
        new_secret_value,
        options: rotation_options,
    } = rotation;
    let params = M::stored_params(rotation_options.optional_params)
        .map_err(|source| RotationError::Operation { source })?;
    let request = SecretRotation {
        current_secret_name,
        new_secret_name,
        new_secret_value,
        options: SecretOptions {
            optional_params: params.as_ref(),
            timeout: rotation_options.timeout,
        },
    };
    let outcome = <M as BaseSecretManager>::async_rotate_secret(manager, request).await;
    let response = outcome.map_err(|error| infallible_rotation(&error))?;
    M::stored_response(response).map_err(|source| RotationError::Operation { source })
}

impl<T: VaultTransport> StoredKeyWriter for HashicorpSecretManager<T> {
    fn async_read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        options: SecretOptions<'borrowed, StoredKeyMap>,
    ) -> SecretFuture<'borrowed, Option<SecretString>, StoredKeyError> {
        Box::pin(read_backend(self, secret_name, options))
    }

    fn async_write_secret<'borrowed>(
        &'borrowed self,
        write: SecretWrite<'borrowed, StoredKeyMap>,
    ) -> SecretFuture<'borrowed, StoredKeyMap, StoredKeyError> {
        Box::pin(mutate_backend(self, Change::Write(write)))
    }

    fn async_delete_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        options: DeleteOptions<'borrowed, StoredKeyMap>,
    ) -> SecretFuture<'borrowed, StoredKeyMap, StoredKeyError> {
        Box::pin(mutate_backend(self, Change::Delete(secret_name, options)))
    }

    fn async_rotate_secret<'borrowed>(
        &'borrowed self,
        rotation: SecretRotation<'borrowed, StoredKeyMap>,
    ) -> SecretFuture<'borrowed, StoredKeyMap, RotationError<StoredKeyError>> {
        Box::pin(rotate_backend(self, rotation))
    }
}

impl<T: ConjurTransport> StoredKeyWriter for CyberArkSecretManager<T> {
    fn async_read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        options: SecretOptions<'borrowed, StoredKeyMap>,
    ) -> SecretFuture<'borrowed, Option<SecretString>, StoredKeyError> {
        Box::pin(read_backend(self, secret_name, options))
    }

    fn async_write_secret<'borrowed>(
        &'borrowed self,
        write: SecretWrite<'borrowed, StoredKeyMap>,
    ) -> SecretFuture<'borrowed, StoredKeyMap, StoredKeyError> {
        Box::pin(mutate_backend(self, Change::Write(write)))
    }

    fn async_delete_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        options: DeleteOptions<'borrowed, StoredKeyMap>,
    ) -> SecretFuture<'borrowed, StoredKeyMap, StoredKeyError> {
        Box::pin(mutate_backend(self, Change::Delete(secret_name, options)))
    }

    fn async_rotate_secret<'borrowed>(
        &'borrowed self,
        rotation: SecretRotation<'borrowed, StoredKeyMap>,
    ) -> SecretFuture<'borrowed, StoredKeyMap, RotationError<StoredKeyError>> {
        Box::pin(rotate_backend(self, rotation))
    }
}
