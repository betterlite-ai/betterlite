use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::capture_rate::settings::{
    SpendCaptureProvider, SpendCaptureRateCheckSettings,
};
use betterlite_models::capture_rate::{CHECK_JOB_ID, CHECK_LOCK_TTL_SECONDS};
use betterlite_provider::billing::{BillingHttpGet, OPENAI_ADMIN_KEY_ENV_VAR};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_server::spend::capture_rate::credentials::{
    BillingCredentialError, BillingCredentials,
};
use betterlite_server::spend::capture_rate::store::PostgresCapturedSpend;
use betterlite_server::spend::capture_rate::{
    CaptureRateAlert, CaptureRateJob, CaptureRatePublisher, run_check,
};
use secrecy::SecretString;
use tokio::sync::Mutex as AsyncMutex;

use super::super::ports::{CaptureRateJobs, SpendLockManager};
use super::worker::{OffRuntimeError, merge_oidc_cache, run_off_runtime};
use crate::db_config_overlay::environ::Workers;
use crate::job_scheduler::Clock;

const OPEN_SOURCE_PROVIDERS: [SpendCaptureProvider; 1] = [SpendCaptureProvider::Openai];

pub struct CaptureRateParts<E: StdError + Send + Sync + 'static> {
    pub store: Arc<PostgresStore>,
    pub secrets: SecretLookup,
    pub environment: Arc<AsyncMutex<BTreeMap<String, String>>>,
    pub workers: Arc<Workers>,
    pub http_get: Arc<dyn BillingHttpGet>,
    pub publisher: Arc<dyn CaptureRatePublisher>,
    pub alert: Arc<dyn CaptureRateAlert<Error = E>>,
    pub clock: Arc<dyn Clock>,
}

pub struct CaptureRate<E: StdError + Send + Sync + 'static> {
    parts: CaptureRateParts<E>,
}

impl<E> CaptureRate<E>
where
    E: StdError + Send + Sync + 'static,
{
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B10299 builds this port through its fixed constructor
    pub const fn new(parts: CaptureRateParts<E>) -> Self {
        Self { parts }
    }

    async fn resolve_admin_key(&self) -> Result<Option<SecretString>, ResolveKeyError> {
        let environment = self.parts.environment.lock().await.clone();
        let lookup = self.parts.secrets.clone();
        let outcome = run_off_runtime(&self.parts.workers, move || {
            let key = lookup.get_secret_str(&environment, OPENAI_ADMIN_KEY_ENV_VAR, None);
            (key, lookup)
        })
        .await
        .map_err(ResolveKeyError::Worker)?;
        let (key, fetched) = outcome;
        merge_oidc_cache(&self.parts.secrets, fetched);
        key.map_err(ResolveKeyError::Lookup)
    }
}

#[derive(Debug, thiserror::Error)]
enum ResolveKeyError {
    #[error("the billing admin credential could not be read")]
    Lookup(#[source] SecretLookupError),
    #[error("the background worker for the billing credential failed: {0}")]
    Worker(#[source] OffRuntimeError),
}

struct ResolvedBillingCredentials {
    key: Option<SecretString>,
}

impl BillingCredentials for ResolvedBillingCredentials {
    fn admin_key(&self) -> Result<Option<SecretString>, BillingCredentialError> {
        Ok(self.key.clone())
    }
}

#[derive(Clone, Copy)]
enum AlertWindow {
    Undecided,
    Suppressed,
    Claimed,
}

struct WindowAlert<'alert, E: StdError + Send + Sync + 'static> {
    alert: &'alert dyn CaptureRateAlert<Error = E>,
    lock: &'alert dyn SpendLockManager,
    window: Mutex<AlertWindow>,
}

#[async_trait]
impl<E> CaptureRateAlert for WindowAlert<'_, E>
where
    E: StdError + Send + Sync + 'static,
{
    type Error = E;

    async fn alert(&self, message: &str) -> Result<(), E> {
        let current = {
            let guard = self.window.lock().unwrap_or_else(PoisonError::into_inner);
            *guard
        };
        match current {
            AlertWindow::Suppressed => return Ok(()),
            AlertWindow::Claimed => return self.alert.alert(message).await,
            AlertWindow::Undecided => {}
        }
        let claimed = !matches!(
            self.lock
                .acquire_lock(CHECK_JOB_ID, Some(CHECK_LOCK_TTL_SECONDS), true)
                .await,
            Some(false)
        );
        {
            let mut guard = self.window.lock().unwrap_or_else(PoisonError::into_inner);
            *guard = if claimed {
                AlertWindow::Claimed
            } else {
                AlertWindow::Suppressed
            }
        };
        if claimed {
            self.alert.alert(message).await
        } else {
            tracing::info!("Spend capture-rate check: another pod alerted this window");
            Ok(())
        }
    }
}

#[async_trait]
impl<E> CaptureRateJobs for CaptureRate<E>
where
    E: StdError + Send + Sync + 'static,
{
    async fn run(
        &self,
        settings: Option<SpendCaptureRateCheckSettings>,
        lock: Arc<dyn SpendLockManager>,
    ) {
        let Some(active) = settings else {
            for provider in OPEN_SOURCE_PROVIDERS {
                self.parts.publisher.publish(provider, None);
            }
            return;
        };
        let today = self.parts.clock.now().date_naive();
        let key = match self.resolve_admin_key().await {
            Ok(key) => key,
            Err(error) => {
                tracing::error!("spend capture rate check failed: {error}");
                return;
            }
        };
        let credentials = ResolvedBillingCredentials { key };
        let alert = WindowAlert {
            alert: self.parts.alert.as_ref(),
            lock: lock.as_ref(),
            window: Mutex::new(AlertWindow::Undecided),
        };
        let captured = PostgresCapturedSpend {
            store: PostgresStore::clone(self.parts.store.as_ref()),
        };
        let job = CaptureRateJob {
            spend: &captured,
            http_get: self.parts.http_get.as_ref(),
            credentials: &credentials,
            publisher: self.parts.publisher.as_ref(),
            alert: &alert,
        };
        let outcome = run_check(&job, &active, Some(today)).await;
        if let Err(error) = outcome {
            tracing::error!("spend capture rate check failed: {error}");
        }
    }
}
