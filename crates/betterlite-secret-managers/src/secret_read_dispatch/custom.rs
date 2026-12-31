use std::sync::Arc;

use secrecy::SecretString;
use tokio::task::JoinSet;

use super::SecretManagerClient;
use super::error::SecretDispatchError;
use super::settings::SecretManagerSettings;

pub(super) async fn read(
    client: &SecretManagerClient,
    secret_name: &str,
    settings: Option<&SecretManagerSettings>,
) -> Result<Option<SecretString>, SecretDispatchError> {
    let SecretManagerClient::Custom(handle) = client else {
        return Err(SecretDispatchError::CustomWrongClient {
            actual: client.class_name(),
        });
    };
    let manager = Arc::clone(handle);
    let name = secret_name.to_owned();
    let optional_params = settings.map(|provided| provided.optional_params.clone());
    // LiteLLM's handler calls the user's sync_read_secret, and that code may block
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || manager.sync_read_secret(&name, optional_params.as_ref()));
    let joined = tasks
        .join_next()
        .await
        .ok_or(SecretDispatchError::CustomTaskMissing)?;
    let secret = joined
        .map_err(|source| SecretDispatchError::CustomTask { source })?
        .map_err(SecretDispatchError::Custom)?;
    secret
        .map(Some)
        .ok_or_else(|| SecretDispatchError::CustomMissing {
            secret_name: secret_name.to_owned(),
        })
}
