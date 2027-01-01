use std::cell::Cell;
use std::future::poll_fn;
use std::pin::pin;
use std::sync::Arc;
use std::task::Poll;

use secrecy::SecretString;
use tokio::task::JoinSet;
use tokio::time::error::Elapsed;
use tokio::time::{Instant, timeout_at};

use super::SecretManagerClient;
use super::error::SecretDispatchError;
use super::settings::SecretManagerSettings;
use crate::secret_lookup::error::SecretLookupError;
use crate::secret_lookup::live::LiveSecrets;

thread_local! {
    static CANCELLABLE: Cell<bool> = const { Cell::new(false) };
}

struct ReadScope(bool);

impl Drop for ReadScope {
    fn drop(&mut self) {
        CANCELLABLE.set(self.0);
    }
}

impl LiveSecrets {
    pub async fn secret_str_until(
        &self,
        name: &str,
        deadline: Instant,
    ) -> Result<Result<Option<SecretString>, SecretLookupError>, Elapsed> {
        let mut lookup = pin!(self.secret_str(name));
        // Scope each poll so a suspended lookup never changes dispatch for another task on this worker.
        let scoped = poll_fn(|context| {
            // timeout_at polls the lookup first, even if a lock became available after expiry.
            if Instant::now() >= deadline {
                return Poll::Pending;
            }
            let _scope = ReadScope(CANCELLABLE.replace(true));
            lookup.as_mut().poll(context)
        });
        timeout_at(deadline, scoped).await
    }
}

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
    let params = settings.map(|provided| &provided.optional_params);
    // A running sync_read_secret cannot be aborted, even when its JoinSet is dropped.
    let secret = if CANCELLABLE.get() {
        handle.async_read_secret(secret_name, params).await
    } else {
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
    .map_err(SecretDispatchError::Custom)?;
    secret
        .map(Some)
        .ok_or_else(|| SecretDispatchError::CustomMissing {
            secret_name: secret_name.to_owned(),
        })
}
