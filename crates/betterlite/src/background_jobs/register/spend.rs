use std::sync::Arc;

use betterlite_server_management::ui_session_cleanup::CLEANUP_JOB_NAME;

use crate::background_jobs::error::BackgroundJobError;
use crate::background_jobs::inputs::BackgroundJobInputs;
use crate::background_jobs::ports::BackgroundScheduler;
use crate::background_jobs::{KEY_ROTATION_JOB_ID, PROMETHEUS_BUDGET_METRICS_JOB_ID};
use crate::job_scheduler::JobSpec;
use crate::job_scheduler::triggers::IntervalTrigger;
use crate::scheduled_job_stagger::NextRunTime;

use super::{env_flag, env_integer, interval_seconds};

mod capture;
mod exports;
mod ptu;

pub(super) async fn register(
    scheduler: &mut dyn BackgroundScheduler,
    inputs: &BackgroundJobInputs,
) -> Result<(), BackgroundJobError> {
    exports::register(scheduler, inputs).await?;
    prometheus_budget(scheduler, inputs)?;
    key_rotation(scheduler, inputs)?;
    ui_session_cleanup(scheduler, inputs)?;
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
        id: PROMETHEUS_BUDGET_METRICS_JOB_ID.to_owned(),
        trigger: Box::new(IntervalTrigger { seconds }),
        run: Arc::clone(run),
        replace_existing: true,
        next_run_time: NextRunTime::Unset,
        misfire_grace_seconds: None,
        max_instances: None,
    })?;
    Ok(())
}

fn key_rotation(
    scheduler: &mut dyn BackgroundScheduler,
    inputs: &BackgroundJobInputs,
) -> Result<(), BackgroundJobError> {
    if !env_flag(&inputs.environment, "LITELLM_KEY_ROTATION_ENABLED")?.unwrap_or(false) {
        return Ok(());
    }
    let seconds = interval_seconds(
        env_integer(
            &inputs.environment,
            "LITELLM_KEY_ROTATION_CHECK_INTERVAL_SECONDS",
            86_400,
        )?,
        "LITELLM_KEY_ROTATION_CHECK_INTERVAL_SECONDS",
    )?;
    let factory = Arc::clone(&inputs.handles.key_rotation);
    let run = factory(Arc::clone(&inputs.spend_lock));
    scheduler.insert_job(JobSpec {
        id: KEY_ROTATION_JOB_ID.to_owned(),
        trigger: Box::new(IntervalTrigger { seconds }),
        run,
        replace_existing: false,
        next_run_time: NextRunTime::Unset,
        misfire_grace_seconds: None,
        max_instances: None,
    })?;
    Ok(())
}

fn ui_session_cleanup(
    scheduler: &mut dyn BackgroundScheduler,
    inputs: &BackgroundJobInputs,
) -> Result<(), BackgroundJobError> {
    if !env_flag(
        &inputs.environment,
        "LITELLM_EXPIRED_UI_SESSION_KEY_CLEANUP_ENABLED",
    )?
    .unwrap_or(false)
    {
        return Ok(());
    }
    let seconds = interval_seconds(
        env_integer(
            &inputs.environment,
            "LITELLM_EXPIRED_UI_SESSION_KEY_CLEANUP_INTERVAL_SECONDS",
            86_400,
        )?,
        "LITELLM_EXPIRED_UI_SESSION_KEY_CLEANUP_INTERVAL_SECONDS",
    )?;
    let factory = Arc::clone(&inputs.handles.ui_session_cleanup);
    let run = factory(Arc::clone(&inputs.spend_lock));
    scheduler.insert_job(JobSpec {
        id: CLEANUP_JOB_NAME.to_owned(),
        trigger: Box::new(IntervalTrigger { seconds }),
        run,
        replace_existing: false,
        next_run_time: NextRunTime::Unset,
        misfire_grace_seconds: None,
        max_instances: None,
    })?;
    Ok(())
}
