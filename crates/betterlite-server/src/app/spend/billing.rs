use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::runtime::Handle;
use tokio::sync::Semaphore;
use tokio::time::timeout;

use super::secrets::{WorkerError, off_runtime};
use crate::spend::capture_rate::credentials::{
    BillingCredentialError, BillingCredentials, SecretBillingCredentials,
};
use crate::spend::capture_route::handler::{CaptureKey, CaptureRateHandle};
use crate::spend::capture_route::server_handle;
use crate::spend::runtime::SpendRuntimeSlot;
use crate::state::ServerState;
use crate::state::shared::Shared;

const BILLING_LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub(super) struct LiveBilling {
    secrets: LiveSecrets,
    runtime: SpendRuntimeSlot,
    slots: Arc<Semaphore>,
}

impl From<&Shared> for LiveBilling {
    fn from(shared: &Shared) -> Self {
        Self {
            secrets: shared.live_secrets.clone(),
            runtime: Arc::clone(&shared.spend_runtime),
            slots: Arc::new(Semaphore::new(4)),
        }
    }
}

impl From<WorkerError> for BillingCredentialError {
    fn from(error: WorkerError) -> Self {
        match error {
            WorkerError::Closed(source) => Self::Closed(source),
            WorkerError::Start(source) => Self::Start(source),
            WorkerError::MissingResult(source) => Self::MissingResult(source),
        }
    }
}

#[async_trait]
impl BillingCredentials for LiveBilling {
    fn admin_key(&self) -> Result<Option<SecretString>, BillingCredentialError> {
        if Handle::try_current().is_ok() {
            return Err(BillingCredentialError::Unavailable);
        }
        let environment = self.secrets.environment.blocking_lock().clone();
        SecretBillingCredentials {
            lookup: &self.secrets.lookup,
            environment: &environment,
        }
        .admin_key()
    }

    async fn resolve(&self) -> Result<Option<SecretString>, BillingCredentialError> {
        let Some(runtime) = self.runtime.get() else {
            return Err(BillingCredentialError::Unavailable);
        };
        let billing = self.clone();
        let lookup = off_runtime(&runtime.tasks, &self.slots, move || {
            BillingCredentials::admin_key(&billing)
        });
        timeout(BILLING_LOOKUP_TIMEOUT, lookup).await??
    }
}

#[async_trait]
impl CaptureKey for LiveBilling {
    async fn admin_key(&self) -> Result<Option<SecretString>, BillingCredentialError> {
        Ok(self
            .resolve()
            .await?
            .filter(|key| !key.expose_secret().is_empty()))
    }
}

pub(super) fn capture_handle(state: &ServerState) -> CaptureRateHandle {
    let shared = &state.shared;
    let mut handle = server_handle(shared);
    if shared.spend_runtime.get().is_some() {
        handle.credentials = Arc::new(LiveBilling::from(shared.as_ref()));
    }
    handle
}
