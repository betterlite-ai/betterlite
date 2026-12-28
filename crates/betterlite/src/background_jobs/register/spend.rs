use std::sync::Arc;

use crate::background_jobs::PROMETHEUS_BUDGET_JOB_ID;
use crate::background_jobs::error::BackgroundJobError;
use crate::background_jobs::inputs::BackgroundJobInputs;
use crate::background_jobs::ports::BackgroundScheduler;
use crate::job_scheduler::JobSpec;
use crate::job_scheduler::triggers::IntervalTrigger;
use crate::scheduled_job_stagger::NextRunTime;

mod capture;
mod exports;
mod ptu;

pub(super) async fn register(
    scheduler: &mut dyn BackgroundScheduler,
    inputs: &mut BackgroundJobInputs,
) -> Result<(), BackgroundJobError> {
    exports::register(scheduler, inputs).await?;
    prometheus_budget(scheduler, inputs)?;
    // The subscriber can replace general settings during export setup.
    inputs.general_settings = (inputs.current_general_settings)().await;
    capture::register(scheduler, inputs)?;
    ptu::register(scheduler, inputs).await?;
    Ok(())
}

fn prometheus_budget(
    scheduler: &mut dyn BackgroundScheduler,
    inputs: &BackgroundJobInputs,
) -> Result<(), BackgroundJobError> {
    let budget = &inputs.prometheus_budget;
    if !budget.settings.initialize_budget_metrics {
        return Ok(());
    }
    let Some(run) = &budget.refresh else {
        return Ok(());
    };
    let minutes = budget.settings.refresh_interval_minutes;
    let seconds = minutes
        .checked_mul(60)
        .and_then(|value| u64::try_from(value).ok())
        .ok_or_else(|| BackgroundJobError::InvalidInterval {
            name: "prometheus_budget_metrics_refresh_interval_minutes".to_owned(),
            value: minutes,
        })?;
    scheduler.insert_job(JobSpec {
        id: PROMETHEUS_BUDGET_JOB_ID.to_owned(),
        trigger: Box::new(IntervalTrigger { seconds }),
        run: Arc::clone(run),
        replace_existing: true,
        next_run_time: NextRunTime::Unset,
        misfire_grace_seconds: None,
        max_instances: None,
    })?;
    Ok(())
}
