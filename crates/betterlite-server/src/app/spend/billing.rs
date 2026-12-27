use std::sync::Arc;

use async_trait::async_trait;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::SecretString;
use tokio::sync::Semaphore;

use super::secrets::off_runtime;
use crate::spend::capture_rate::credentials::{
    BillingCredentialError, BillingCredentials, SecretBillingCredentials,
};
use crate::spend::capture_rate::store::{CapturedSpendSource, PostgresCapturedSpend};
use crate::spend::capture_route::handler::CaptureRateHandle;
use crate::spend::runtime::SpendRuntimeSlot;
use crate::state::ServerState;

#[derive(Clone)]
struct LiveBilling {
    secrets: LiveSecrets,
    runtime: SpendRuntimeSlot,
    slots: Arc<Semaphore>,
}

#[async_trait]
impl BillingCredentials for LiveBilling {
    fn admin_key(&self) -> Result<Option<SecretString>, BillingCredentialError> {
        let environment = self.secrets.environment.blocking_lock().clone();
        SecretBillingCredentials {
            lookup: &self.secrets.lookup,
            environment: &environment,
        }
        .admin_key()
    }

    async fn resolve(&self) -> Result<Option<SecretString>, BillingCredentialError> {
        let runtime = self
            .runtime
            .get()
            .ok_or(BillingCredentialError::Unavailable)?;
        let billing = self.clone();
        off_runtime(&runtime.tasks, &self.slots, move || billing.admin_key())
            .await
            .map_err(|error| {
                tracing::error!(%error, "billing credential lookup failed");
                BillingCredentialError::Unavailable
            })?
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
