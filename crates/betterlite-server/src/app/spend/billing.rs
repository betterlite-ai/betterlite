use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::Semaphore;
use tokio::time::timeout;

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

#[async_trait]
impl BillingCredentials for LiveBilling {
    async fn admin_key(&self) -> Result<Option<SecretString>, BillingCredentialError> {
        let environment = self.secrets.environment.lock().await.clone();
        SecretBillingCredentials {
            lookup: &self.secrets.lookup,
            environment: &environment,
        }
        .admin_key()
        .await
    }

    async fn resolve(&self) -> Result<Option<SecretString>, BillingCredentialError> {
        let Some(runtime) = self.runtime.get() else {
            return Err(BillingCredentialError::Unavailable);
        };
        let lookup = runtime.tasks.track_future(async {
            let _slot = self
                .slots
                .acquire()
                .await
                .map_err(BillingCredentialError::Closed)?;
            BillingCredentials::admin_key(self).await
        });
        timeout(BILLING_LOOKUP_TIMEOUT, lookup).await?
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
