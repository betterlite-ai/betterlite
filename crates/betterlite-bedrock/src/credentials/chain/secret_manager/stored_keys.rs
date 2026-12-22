use std::io;
use std::sync::Arc;

use betterlite_secret_managers::aws::AwsSecretsManager;
use betterlite_secret_managers::aws::request_signing::AwsOptionalParams;
use betterlite_secret_managers::aws_secret_reads::AwsReadError;
use betterlite_secret_managers::aws_secrets::{AwsSecretClient, SecretActionResponse};
use betterlite_secret_managers::secret_contracts::options::{
    DeleteOptions, SecretOptions, SecretRotation, SecretWrite,
};
use betterlite_secret_managers::secret_contracts::stored_keys::aws_params::AwsStoredParams;
use betterlite_secret_managers::secret_contracts::stored_keys::error::StoredKeyError;
use betterlite_secret_managers::secret_contracts::stored_keys::{
    StoredKeyMap, StoredKeyWriter, deserialize_params,
};
use betterlite_secret_managers::secret_contracts::{
    BaseSecretManager as _, RotationError, SecretFuture,
};
use betterlite_secret_managers::secret_read_dispatch::aws_http::{AwsHttpError, AwsHttpTransport};
use secrecy::{ExposeSecret as _, SecretString};
use uuid::Uuid;

use super::SecretManagerCredentialError;
use crate::credentials::chain::AwsCredentialChain;

type AwsWriterError = AwsReadError<SecretManagerCredentialError, AwsHttpError>;
type KeyMapResult = Result<StoredKeyMap, StoredKeyError>;

pub struct AwsStoredKeyWriter(pub Arc<AwsSecretsManager<AwsCredentialChain, AwsHttpTransport>>);

enum AwsMutation<'borrowed> {
    Write(SecretWrite<'borrowed, StoredKeyMap>),
    Delete(&'borrowed str, DeleteOptions<'borrowed, StoredKeyMap>),
}

fn rotation_error(error: RotationError<AwsWriterError>) -> RotationError<StoredKeyError> {
    match error {
        RotationError::CurrentSecretNotFound => RotationError::CurrentSecretNotFound,
        RotationError::NewSecretNotVerified => RotationError::NewSecretNotVerified,
        RotationError::SameName => RotationError::SameName,
        RotationError::Operation { source } => RotationError::Operation {
            source: StoredKeyError::Aws(io::Error::other(source)),
        },
    }
}

impl AwsStoredKeyWriter {
    fn secret_client(&self) -> AwsSecretClient<'_, AwsCredentialChain, AwsHttpTransport> {
        let next_token: fn() -> Uuid = Uuid::new_v4;
        AwsSecretClient {
            manager: self.0.as_ref(),
            next_token,
        }
    }
}

async fn read_aws(
    writer: &AwsStoredKeyWriter,
    secret_name: &str,
    options: SecretOptions<'_, StoredKeyMap>,
) -> Result<Option<SecretString>, StoredKeyError> {
    let params = deserialize_params::<AwsStoredParams>(options.optional_params)?
        .map(AwsOptionalParams::from);
    let request = SecretOptions {
        optional_params: params.as_ref(),
        timeout: options.timeout,
    };
    let client = writer.secret_client();
    client
        .async_read_secret(secret_name, request)
        .await
        .map_err(|source| StoredKeyError::Aws(io::Error::other(source)))
}

fn parsed_aws(response: &SecretActionResponse) -> Result<StoredKeyMap, StoredKeyError> {
    serde_json::from_str::<StoredKeyMap>(response.body.expose_secret())
        .map_err(StoredKeyError::Response)
}

async fn mutate_aws(writer: &AwsStoredKeyWriter, mutation: AwsMutation<'_>) -> KeyMapResult {
    let client = writer.secret_client();
    match mutation {
        AwsMutation::Write(write) => {
            let params = deserialize_params::<AwsStoredParams>(write.options.optional_params)?
                .map(AwsOptionalParams::from);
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
            let response = client
                .async_write_secret(request)
                .await
                .map_err(|source| StoredKeyError::Aws(io::Error::other(source)))?;
            parsed_aws(&response)
        }
        AwsMutation::Delete(secret_name, options) => {
            let params = deserialize_params::<AwsStoredParams>(options.operation.optional_params)?
                .map(AwsOptionalParams::from);
            let request = DeleteOptions {
                recovery_window_in_days: options.recovery_window_in_days,
                operation: SecretOptions {
                    optional_params: params.as_ref(),
                    timeout: options.operation.timeout,
                },
            };
            let response = client
                .async_delete_secret(secret_name, request)
                .await
                .map_err(|source| StoredKeyError::Aws(io::Error::other(source)))?;
            parsed_aws(&response)
        }
    }
}

async fn rotate_aws(
    writer: &AwsStoredKeyWriter,
    rotation: SecretRotation<'_, StoredKeyMap>,
) -> Result<StoredKeyMap, RotationError<StoredKeyError>> {
    if rotation.current_secret_name == rotation.new_secret_name {
        rotate_same_name(writer, rotation).await
    } else {
        rotate_to_new_name(writer, rotation).await
    }
}

async fn rotate_same_name(
    writer: &AwsStoredKeyWriter,
    rotation: SecretRotation<'_, StoredKeyMap>,
) -> Result<StoredKeyMap, RotationError<StoredKeyError>> {
    let SecretRotation {
        current_secret_name,
        new_secret_name,
        new_secret_value,
        options: rotation_options,
    } = rotation;
    let client = writer.secret_client();
    let params = deserialize_params::<AwsStoredParams>(rotation_options.optional_params)
        .map_err(|source| RotationError::Operation { source })?
        .map(AwsOptionalParams::from);
    let response = client
        .async_rotate_secret(SecretRotation {
            current_secret_name,
            new_secret_name,
            new_secret_value,
            options: SecretOptions {
                optional_params: params.as_ref(),
                timeout: rotation_options.timeout,
            },
        })
        .await
        .map_err(rotation_error)?;
    parsed_aws(&response).map_err(|source| RotationError::Operation { source })
}

async fn rotate_to_new_name(
    writer: &AwsStoredKeyWriter,
    rotation: SecretRotation<'_, StoredKeyMap>,
) -> Result<StoredKeyMap, RotationError<StoredKeyError>> {
    let SecretRotation {
        current_secret_name,
        new_secret_name,
        new_secret_value,
        options: rotation_options,
    } = rotation;
    let client = writer.secret_client();
    // LiteLLM pops params per request, so each rotation step must re-deserialize its own copy.
    let current = read_aws(
        writer,
        current_secret_name,
        SecretOptions {
            optional_params: rotation_options.optional_params,
            timeout: rotation_options.timeout,
        },
    )
    .await
    .map_err(|source| RotationError::Operation { source })?;
    if current.is_none() {
        return Err(RotationError::CurrentSecretNotFound);
    }

    let description = format!("Rotated from {current_secret_name}");
    let written = mutate_aws(
        writer,
        AwsMutation::Write(SecretWrite {
            secret_name: new_secret_name,
            secret_value: new_secret_value,
            description: Some(&description),
            options: SecretOptions {
                optional_params: rotation_options.optional_params,
                timeout: rotation_options.timeout,
            },
            tags: None,
        }),
    )
    .await
    .map_err(|source| RotationError::Operation { source })?;

    let created = read_aws(
        writer,
        new_secret_name,
        SecretOptions {
            optional_params: rotation_options.optional_params,
            timeout: rotation_options.timeout,
        },
    )
    .await
    .map_err(|source| RotationError::Operation { source })?;
    if created.is_none() {
        return Err(RotationError::NewSecretNotVerified);
    }

    let delete_params = deserialize_params::<AwsStoredParams>(rotation_options.optional_params)
        .map_err(|source| RotationError::Operation { source })?
        .map(AwsOptionalParams::from);
    client
        .async_delete_secret(
            current_secret_name,
            DeleteOptions {
                recovery_window_in_days: 7,
                operation: SecretOptions {
                    optional_params: delete_params.as_ref(),
                    timeout: rotation_options.timeout,
                },
            },
        )
        .await
        .map_err(|source| RotationError::Operation {
            source: StoredKeyError::Aws(io::Error::other(source)),
        })?;
    Ok(written)
}

impl StoredKeyWriter for AwsStoredKeyWriter {
    fn async_read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        options: SecretOptions<'borrowed, StoredKeyMap>,
    ) -> SecretFuture<'borrowed, Option<SecretString>, StoredKeyError> {
        Box::pin(read_aws(self, secret_name, options))
    }

    fn async_write_secret<'borrowed>(
        &'borrowed self,
        write: SecretWrite<'borrowed, StoredKeyMap>,
    ) -> SecretFuture<'borrowed, StoredKeyMap, StoredKeyError> {
        Box::pin(mutate_aws(self, AwsMutation::Write(write)))
    }

    fn async_delete_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        options: DeleteOptions<'borrowed, StoredKeyMap>,
    ) -> SecretFuture<'borrowed, StoredKeyMap, StoredKeyError> {
        Box::pin(mutate_aws(self, AwsMutation::Delete(secret_name, options)))
    }

    fn async_rotate_secret<'borrowed>(
        &'borrowed self,
        rotation: SecretRotation<'borrowed, StoredKeyMap>,
    ) -> SecretFuture<'borrowed, StoredKeyMap, RotationError<StoredKeyError>> {
        Box::pin(rotate_aws(self, rotation))
    }
}

mod tests;
