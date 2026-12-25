use std::sync::Arc;

use betterlite_server_management::ui_session_cleanup::CLEANUP_JOB_NAME;

use crate::background_jobs::error::BackgroundJobError;
use crate::background_jobs::inputs::{BackgroundJobInputs, LockedJobFactory};
use crate::background_jobs::ports::BackgroundScheduler;
use crate::background_jobs::{KEY_ROTATION_JOB_ID, PROMETHEUS_BUDGET_JOB_ID};
use crate::job_scheduler::JobSpec;
use crate::job_scheduler::triggers::IntervalTrigger;
use crate::scheduled_job_stagger::NextRunTime;

use super::{env_parsed, interval_seconds};

mod capture;
mod exports;
mod ptu;

struct LockedJobNames {
    enabled_env: &'static str,
    interval_env: &'static str,
    id: &'static str,
    label: &'static str,
}

const KEY_ROTATION: LockedJobNames = LockedJobNames {
    enabled_env: "LITELLM_KEY_ROTATION_ENABLED",
    interval_env: "LITELLM_KEY_ROTATION_CHECK_INTERVAL_SECONDS",
    id: KEY_ROTATION_JOB_ID,
    label: "key rotation",
};
const UI_CLEANUP: LockedJobNames = LockedJobNames {
    enabled_env: "LITELLM_EXPIRED_UI_SESSION_KEY_CLEANUP_ENABLED",
    interval_env: "LITELLM_EXPIRED_UI_SESSION_KEY_CLEANUP_INTERVAL_SECONDS",
    id: CLEANUP_JOB_NAME,
    label: "expired UI session key cleanup",
};

pub(super) async fn register(
    scheduler: &mut dyn BackgroundScheduler,
    inputs: &BackgroundJobInputs,
) -> Result<(), BackgroundJobError> {
    exports::register(scheduler, inputs).await?;
    prometheus_budget(scheduler, inputs)?;
    locked_env_job(
        scheduler,
        inputs,
        &KEY_ROTATION,
        &inputs.handles.key_rotation,
    )?;
    locked_env_job(
        scheduler,
        inputs,
        &UI_CLEANUP,
        &inputs.handles.ui_session_cleanup,
    )?;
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

fn locked_env_job(
    scheduler: &mut dyn BackgroundScheduler,
    inputs: &BackgroundJobInputs,
    names: &LockedJobNames,
    factory: &LockedJobFactory,
) -> Result<(), BackgroundJobError> {
    let Some(enabled) = env_parsed(&inputs.environment, names.enabled_env, betterlite_env::flag)?
    else {
        return Ok(());
    };
    if !enabled {
        return Ok(());
    }
    let seconds = match interval_seconds(
        env_parsed::<i64>(
            &inputs.environment,
            names.interval_env,
            betterlite_env::number,
        )?
        .unwrap_or(86_400),
        names.interval_env,
    ) {
        Ok(seconds) => seconds,
        Err(error) => {
            tracing::warn!("Failed to setup {} job: {error}", names.label);
            return Ok(());
        }
    };
    scheduler.insert_job(JobSpec {
        id: names.id.to_owned(),
        trigger: Box::new(IntervalTrigger { seconds }),
        run: factory(Arc::clone(&inputs.spend_lock)),
        replace_existing: false,
        next_run_time: NextRunTime::Unset,
        misfire_grace_seconds: None,
        max_instances: None,
    })?;
    Ok(())
}
