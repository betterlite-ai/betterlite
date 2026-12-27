use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::SecretString;
use tokio::runtime::Handle;
use tokio::sync::Semaphore;
use tokio::time::timeout;

use super::secrets::{WorkerError, off_runtime};
use crate::spend::capture_rate::credentials::{
    BillingCredentialError, BillingCredentials, SecretBillingCredentials,
};
use crate::spend::capture_rate::store::{CapturedSpendSource, PostgresCapturedSpend};
use crate::spend::capture_route::handler::CaptureRateHandle;
use crate::spend::runtime::SpendRuntimeSlot;
use crate::state::ServerState;

const BILLING_LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
struct LiveBilling {
    secrets: LiveSecrets,
    runtime: SpendRuntimeSlot,
    slots: Arc<Semaphore>,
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
        let lookup = off_runtime(&runtime.tasks, &self.slots, move || billing.admin_key());
        timeout(BILLING_LOOKUP_TIMEOUT, lookup).await??
    }
}

pub(super) fn capture_handle(state: &ServerState) -> CaptureRateHandle {
    let shared = &state.shared;
    let spend = shared
        .db
        .as_deref()
        .cloned()
        .map(|store| -> Arc<dyn CapturedSpendSource> { Arc::new(PostgresCapturedSpend { store }) });
    CaptureRateHandle {
        spend,
        http_get: Arc::new(shared.http.clone()),
        credentials: Arc::new(LiveBilling {
            secrets: shared.live_secrets.clone(),
            runtime: Arc::clone(&shared.spend_runtime),
            slots: Arc::new(Semaphore::new(4)),
        }),
    }
}
