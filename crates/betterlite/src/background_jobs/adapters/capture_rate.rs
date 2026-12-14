use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::capture_rate::alert::alert_message;
use betterlite_models::capture_rate::report::CheckResult;
use betterlite_models::capture_rate::settings::{
    SpendCaptureProvider, SpendCaptureRateCheckSettings,
};
use betterlite_models::capture_rate::{CHECK_JOB_ID, CHECK_LOCK_TTL_SECONDS};
use betterlite_provider::billing::BillingHttpGet;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server::spend::capture_rate::credentials::SecretBillingCredentials;
use betterlite_server::spend::capture_rate::report::{ProviderCheck, capture_rate_report};
use betterlite_server::spend::capture_rate::store::PostgresCapturedSpend;
use betterlite_server::spend::capture_rate::{
    CaptureRateAlert, CaptureRateJob, CaptureRateJobError, CaptureRatePublisher,
};
use chrono::{Days, NaiveDate};
use tokio::sync::Mutex as AsyncMutex;

use super::super::ports::{CaptureRateJobs, SpendLockManager};
use crate::job_scheduler::Clock;

const OPEN_SOURCE_PROVIDERS: [SpendCaptureProvider; 1] = [SpendCaptureProvider::Openai];

pub struct CaptureRateParts<E: StdError + Send + Sync + 'static> {
    pub store: Arc<PostgresStore>,
    pub secrets: SecretLookup,
    pub environment: Arc<AsyncMutex<BTreeMap<String, String>>>,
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

    async fn run_check(
        &self,
        settings: &SpendCaptureRateCheckSettings,
        lock: &dyn SpendLockManager,
    ) -> Result<(), CaptureRateJobError<E>> {
        let (start_date, end_date) =
            check_window::<E>(self.parts.clock.now().date_naive(), settings)?;
        let captured = PostgresCapturedSpend {
            store: PostgresStore::clone(self.parts.store.as_ref()),
        };
        let environment = self.parts.environment.lock().await.clone();
        let credentials = SecretBillingCredentials {
            lookup: &self.parts.secrets,
            environment: &environment,
        };
        let job = CaptureRateJob {
            spend: &captured,
            http_get: self.parts.http_get.as_ref(),
            credentials: &credentials,
            publisher: self.parts.publisher.as_ref(),
            alert: self.parts.alert.as_ref(),
        };
        let results = check_providers(&job, settings, start_date, end_date).await?;
        publish_results(self.parts.publisher.as_ref(), &results);
        alert_results(self.parts.alert.as_ref(), &results, lock).await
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
        if let Err(error) = self.run_check(&active, lock.as_ref()).await {
            tracing::error!("spend capture rate check failed: {error}");
        }
    }
}

fn check_window<E>(
    today: NaiveDate,
    settings: &SpendCaptureRateCheckSettings,
) -> Result<(NaiveDate, NaiveDate), CaptureRateJobError<E>>
where
    E: StdError + Send + Sync + 'static,
{
    let end_date = today
        .checked_sub_days(Days::new(1))
        .ok_or(CaptureRateJobError::DateRange)?;
    let days_before = settings
        .lookback_days
        .checked_sub(1)
        .and_then(|days| u64::try_from(days).ok())
        .ok_or(CaptureRateJobError::Lookback)?;
    let start_date = end_date
        .checked_sub_days(Days::new(days_before))
        .ok_or(CaptureRateJobError::DateRange)?;
    Ok((start_date, end_date))
}

async fn check_providers<E>(
    job: &CaptureRateJob<'_, E>,
    settings: &SpendCaptureRateCheckSettings,
    start_date: NaiveDate,
    end_date: NaiveDate,
) -> Result<Vec<CheckResult>, CaptureRateJobError<E>>
where
    E: StdError + Send + Sync + 'static,
{
    let mut results = Vec::with_capacity(settings.providers.len());
    for provider in &settings.providers {
        let check = ProviderCheck {
            provider: *provider,
            start_date,
            end_date,
            threshold: settings.threshold,
            openai_project_ids: &settings.openai_project_ids,
        };
        results.push(capture_rate_report(job, &check).await?);
    }
    Ok(results)
}

fn publish_results(publisher: &dyn CaptureRatePublisher, results: &[CheckResult]) {
    for result in results {
        publisher.publish(result.provider(), result.published_rate());
        tracing::info!(
            provider = ?result.provider(),
            rate = ?result.published_rate(),
            "spend capture-rate check finished"
        );
    }
}

async fn alert_results<E>(
    alert: &dyn CaptureRateAlert<Error = E>,
    results: &[CheckResult],
    lock: &dyn SpendLockManager,
) -> Result<(), CaptureRateJobError<E>>
where
    E: StdError + Send + Sync + 'static,
{
    let messages: Vec<String> = results.iter().filter_map(alert_message).collect();
    if messages.is_empty() {
        return Ok(());
    }
    if !claims_alert_window(lock).await {
        tracing::info!("Spend capture-rate check: another pod alerted this window");
        return Ok(());
    }
    for message in messages {
        alert
            .alert(&message)
            .await
            .map_err(CaptureRateJobError::Alert)?;
    }
    Ok(())
}

async fn claims_alert_window(lock: &dyn SpendLockManager) -> bool {
    !matches!(
        lock.acquire_lock(CHECK_JOB_ID, Some(CHECK_LOCK_TTL_SECONDS), true)
            .await,
        Some(false)
    )
}
