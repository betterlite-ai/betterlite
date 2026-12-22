use std::io;
use std::sync::Arc;

use betterlite_secret_managers::aws::AwsSecretsManager;
use betterlite_secret_managers::aws::request_signing::AwsOptionalParams;
use betterlite_secret_managers::aws_secret_reads::AwsReadError;
use betterlite_secret_managers::aws_secrets::AwsSecretClient;
use betterlite_secret_managers::secret_contracts::options::{
    DeleteOptions, SecretOptions, SecretRotation, SecretWrite,
};
use betterlite_secret_managers::secret_contracts::stored_keys::error::StoredKeyError;
use betterlite_secret_managers::secret_contracts::stored_keys::{
    StoredKeyMap, StoredKeyWriter, deserialize_params, parse_response_map,
};
use betterlite_secret_managers::secret_contracts::{
    BaseSecretManager as _, RotationError, SecretFuture,
};
use betterlite_secret_managers::secret_read_dispatch::aws_http::{AwsHttpError, AwsHttpTransport};
use secrecy::SecretString;
use uuid::Uuid;

use super::SecretManagerCredentialError;
use crate::credentials::chain::AwsCredentialChain;

type AwsWriterError = AwsReadError<SecretManagerCredentialError, AwsHttpError>;

pub struct AwsStoredKeyWriter(pub Arc<AwsSecretsManager<AwsCredentialChain, AwsHttpTransport>>);

fn aws_error(source: AwsWriterError) -> StoredKeyError {
    let failure = io::Error::other(source);
    StoredKeyError::Aws(failure)
}

fn rotation_error(error: RotationError<AwsWriterError>) -> RotationError<StoredKeyError> {
    match error {
        RotationError::CurrentSecretNotFound => RotationError::CurrentSecretNotFound,
        RotationError::NewSecretNotVerified => RotationError::NewSecretNotVerified,
        RotationError::SameName => RotationError::SameName,
        RotationError::Operation { source } => RotationError::Operation {
            source: aws_error(source),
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

impl StoredKeyWriter for AwsStoredKeyWriter {
    fn async_read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        options: SecretOptions<'borrowed, StoredKeyMap>,
    ) -> SecretFuture<'borrowed, Option<SecretString>, StoredKeyError> {
        Box::pin(async move {
            let params = deserialize_params::<AwsOptionalParams>(options.optional_params)?;
            let request = SecretOptions {
                optional_params: params.as_ref(),
                timeout: options.timeout,
            };
            let client = self.secret_client();
            client
                .async_read_secret(secret_name, request)
                .await
                .map_err(aws_error)
        })
    }

    fn async_write_secret<'borrowed>(
        &'borrowed self,
        write: SecretWrite<'borrowed, StoredKeyMap>,
    ) -> SecretFuture<'borrowed, StoredKeyMap, StoredKeyError> {
        Box::pin(async move {
            let params = deserialize_params::<AwsOptionalParams>(write.options.optional_params)?;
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
            let client = self.secret_client();
            let response = client
                .async_write_secret(request)
                .await
                .map_err(aws_error)?;
            parse_response_map(&response.body)
        })
    }

    fn async_delete_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        options: DeleteOptions<'borrowed, StoredKeyMap>,
    ) -> SecretFuture<'borrowed, StoredKeyMap, StoredKeyError> {
        Box::pin(async move {
            let params =
                deserialize_params::<AwsOptionalParams>(options.operation.optional_params)?;
            let request = DeleteOptions {
                recovery_window_in_days: options.recovery_window_in_days,
                operation: SecretOptions {
                    optional_params: params.as_ref(),
                    timeout: options.operation.timeout,
                },
            };
            let client = self.secret_client();
            let response = client
                .async_delete_secret(secret_name, request)
                .await
                .map_err(aws_error)?;
            parse_response_map(&response.body)
        })
    }

    fn async_rotate_secret<'borrowed>(
        &'borrowed self,
        rotation: SecretRotation<'borrowed, StoredKeyMap>,
    ) -> SecretFuture<'borrowed, StoredKeyMap, RotationError<StoredKeyError>> {
        Box::pin(async move {
            let params = deserialize_params::<AwsOptionalParams>(rotation.options.optional_params)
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
            let client = self.secret_client();
            let response = client
                .async_rotate_secret(request)
                .await
                .map_err(rotation_error)?;
            parse_response_map(&response.body).map_err(|source| RotationError::Operation { source })
        })
    }
}

mod tests;
