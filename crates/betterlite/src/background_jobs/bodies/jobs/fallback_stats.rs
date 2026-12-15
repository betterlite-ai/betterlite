use std::sync::Arc;

use betterlite_server_management::model_alerts::FallbackStatsAlerts;
use betterlite_server_management::model_alerts::ModelAlertSender;
use betterlite_server_management::model_alerts::fallback_stats::FallbackMetricSource;

use super::super::super::inputs::LockedJobFactory;
use super::super::adapters::{AlertSenderAdapter, FallbackSourceAdapter};
use super::super::ports::{FallbackMetricPort, ModelAlertPort, SpendLockManager};
use crate::job_scheduler::JobFn;
use crate::scheduled_job_stagger::FALLBACK_STATS_JOB_ID;

const FALLBACK_LOCK_TTL_SECONDS: i64 = 3600;

pub(in crate::background_jobs::bodies) fn fallback_stats_factory(
    source: Arc<dyn FallbackMetricPort>,
    sender: Arc<dyn ModelAlertPort>,
) -> LockedJobFactory {
    Arc::new(move |lock| {
        let first_source = Arc::clone(&source);
        let first_sender = Arc::clone(&sender);
        let first_lock = Arc::clone(&lock);
        Arc::new(move || {
            let job_source = Arc::clone(&first_source);
            let job_sender = Arc::clone(&first_sender);
            let job_lock = Arc::clone(&first_lock);
            Box::pin(async move {
                run_fallback_stats(job_source, job_sender, job_lock).await;
            })
        })
    })
}

async fn run_fallback_stats(
    source: Arc<dyn FallbackMetricPort>,
    sender: Arc<dyn ModelAlertPort>,
    lock: Arc<dyn SpendLockManager>,
) {
    if lock
        .acquire_lock(
            FALLBACK_STATS_JOB_ID,
            Some(FALLBACK_LOCK_TTL_SECONDS),
            false,
        )
        .await
        == Some(false)
    {
        return;
    }
    let alerts = FallbackStatsAlerts {
        source: FallbackSourceAdapter(source),
        sender: AlertSenderAdapter(sender),
    };
    alerts.send_fallback_stats().await;
}
