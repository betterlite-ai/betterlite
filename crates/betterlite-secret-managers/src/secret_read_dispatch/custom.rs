use std::io;
use std::sync::Arc;

use secrecy::SecretString;
use tokio::task::JoinSet;
use tokio::time::Instant;

use super::custom_parameters;
use super::error::SecretDispatchError;
use super::{ReadMode, ReadOptions, SecretManagerClient};
use crate::custom_interface::{CustomParams, CustomSecretError, CustomSecretOperation};
use crate::secret_contracts::options::{SecretOptions, SecretTimeout};
use crate::secret_contracts::stored_keys::StoredKeyWriter;
use crate::secret_contracts::stored_keys::error::StoredKeyError;

pub(super) async fn read<'read>(
    client: &SecretManagerClient,
    secret_name: &'read str,
    options: ReadOptions<'read>,
) -> Result<Option<SecretString>, SecretDispatchError> {
    let SecretManagerClient::Custom(handle) = client else {
        return Err(SecretDispatchError::CustomWrongClient {
            actual: client.class_name(),
        });
    };
    let params = options.settings.map(|provided| &provided.optional_params);
    // A running sync_read_secret cannot be aborted, even when its JoinSet is dropped.
    let secret = match options.mode {
        ReadMode::Bounded(deadline) => match options.writer {
            // The proxy installs the same Python manager on both ports. Only this one takes a timeout.
            Some(writer) => bounded(writer, secret_name, params, deadline).await,
            None => handle.async_read_secret(secret_name, params).await,
        },
        ReadMode::Standard => {
            let manager = Arc::clone(handle);
            let name = secret_name.to_owned();
            let optional_params = params.cloned();
            let mut tasks = JoinSet::new();
            tasks.spawn_blocking(move || manager.sync_read_secret(&name, optional_params.as_ref()));
            tasks
                .join_next()
                .await
                .ok_or(SecretDispatchError::CustomTaskMissing)??
        }
    }
    .map_err(SecretDispatchError::Custom)?;
    secret
        .map(Some)
        .ok_or_else(|| SecretDispatchError::CustomMissing {
            secret_name: secret_name.to_owned(),
        })
}

async fn bounded(
    writer: &dyn StoredKeyWriter,
    secret_name: &str,
    params: Option<&CustomParams>,
    deadline: Instant,
) -> Result<Option<SecretString>, CustomSecretError> {
    let converted = params.map(custom_parameters);
    let remaining = deadline.saturating_duration_since(Instant::now());
    let request = SecretOptions {
        optional_params: converted.as_ref(),
        timeout: Some(SecretTimeout::Total(remaining)),
    };
    writer
        .async_read_secret(secret_name, request)
        .await
        .map_err(host_error)
}

fn host_error(error: StoredKeyError) -> CustomSecretError {
    match error {
        StoredKeyError::Custom(source) => source,
        other @ (StoredKeyError::Params(_)
        | StoredKeyError::Response(_)
        | StoredKeyError::Aws(_)
        | StoredKeyError::RequiresAsyncWrite) => CustomSecretError::Host {
            operation: CustomSecretOperation::AsyncRead,
            source: io::Error::other(other),
        },
    }
}
