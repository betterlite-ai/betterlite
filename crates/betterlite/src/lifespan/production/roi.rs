mod tests;

use std::sync::Arc;

use betterlite_server::app::admin::roi::RoiSlot;
use betterlite_server::roi_routes::schedule::run_scheduled_sync;

use crate::job_scheduler::triggers::IntervalTrigger;
use crate::job_scheduler::{BoxFuture, JobFn, JobSpec, ProxyScheduler, SchedulerError};
use crate::scheduled_job_stagger::NextRunTime;

const ROI_REFRESH_JOB_ID: &str = "roi_calculator_refresh";
const ROI_REFRESH_SECONDS: u64 = 30;

// register_scheduled_sync: no misfire_grace_time of its own, and the first run comes one interval after this call
pub(super) fn register_roi_refresh(
    scheduler: &mut ProxyScheduler,
    roi: Arc<RoiSlot>,
) -> Result<(), SchedulerError> {
    let run: JobFn = Arc::new(move || {
        let slot = Arc::clone(&roi);
        let future: BoxFuture<'static, ()> = Box::pin(async move { refresh(&slot).await });
        future
    });
    scheduler.add_job(JobSpec {
        id: ROI_REFRESH_JOB_ID.to_owned(),
        trigger: Box::new(IntervalTrigger {
            seconds: ROI_REFRESH_SECONDS,
        }),
        run,
        replace_existing: true,
        next_run_time: NextRunTime::Unset,
        misfire_grace_seconds: None,
        max_instances: Some(1),
    })
}

// run_scheduled_sync on the routes' state; APScheduler logs a run that raised and keeps the job
async fn refresh(slot: &RoiSlot) {
    let Some(state) = slot.get() else {
        return;
    };
    if let Err(error) = run_scheduled_sync(state).await {
        tracing::error!("ROI calculator scheduled sync failed: {error}");
    }
}
