use std::sync::Arc;

use secrecy::SecretString;
use tokio::task::JoinSet;

use super::error::SecretDispatchError;
use super::{ReadMode, ReadOptions, SecretManagerClient};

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
        ReadMode::Bounded => handle.async_read_secret(secret_name, params).await,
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
