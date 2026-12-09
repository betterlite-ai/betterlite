use std::sync::Arc;

use betterlite_config::capture_rate::decode_capture_rate_settings;
use betterlite_config::sections::settings::SettingsStore;
use betterlite_models::capture_rate::settings::SpendCaptureRateCheckSettings;
use chrono::TimeDelta;

use crate::background_jobs::SPEND_CAPTURE_RATE_CHECK_JOB_ID;
use crate::background_jobs::error::BackgroundJobError;
use crate::background_jobs::inputs::BackgroundJobInputs;
use crate::background_jobs::ports::BackgroundScheduler;
use crate::job_scheduler::triggers::{CronTrigger, CronZone};
use crate::job_scheduler::{BoxFuture, JobFn, JobSpec};
use crate::scheduled_job_stagger::NextRunTime;

pub(super) fn register(
    scheduler: &mut dyn BackgroundScheduler,
    inputs: &BackgroundJobInputs,
) -> Result<(), BackgroundJobError> {
    // Parsed once at registration, so an invalid spend_capture_rate_check stops startup; every run parses it again.
    let _validated = capture_rate_settings(&inputs.general_settings)?;
    let delay = TimeDelta::minutes(2);
    let first_run = inputs
        .clock
        .now()
        .checked_add_signed(delay)
        .ok_or_else(|| BackgroundJobError::OutOfRange {
            name: SPEND_CAPTURE_RATE_CHECK_JOB_ID.to_owned(),
        })?;
    let trigger = CronTrigger::from_crontab("15 1 * * *", CronZone::Utc)?;
    let port = Arc::clone(&inputs.spend_capture_rate);
    let live = Arc::clone(&inputs.current_general_settings);
    let lock = Arc::clone(&inputs.spend_lock);
    let run: JobFn = Arc::new(move || -> BoxFuture<'static, ()> {
        let tick_port = Arc::clone(&port);
        let tick_live = Arc::clone(&live);
        let tick_lock = Arc::clone(&lock);
        Box::pin(async move {
            match capture_rate_settings(&tick_live()) {
                Ok(settings) => tick_port.run(settings, tick_lock).await,
                Err(error) => tracing::error!("spend capture rate check failed: {error}"),
            }
        })
    });
    scheduler.insert_job(JobSpec {
        id: SPEND_CAPTURE_RATE_CHECK_JOB_ID.to_owned(),
        trigger: Box::new(trigger),
        run,
        replace_existing: true,
        next_run_time: NextRunTime::Explicit(Some(first_run)),
        misfire_grace_seconds: Some(inputs.defaults.misfire_grace_seconds),
        max_instances: None,
    })?;
    Ok(())
}

fn capture_rate_settings(
    settings: &SettingsStore,
) -> Result<Option<SpendCaptureRateCheckSettings>, BackgroundJobError> {
    let Some(value) = settings.get("spend_capture_rate_check") else {
        return Ok(None);
    };
    let source = serde_json::json!({
        "general_settings": {
            "spend_capture_rate_check": value,
        },
    })
    .to_string();
    Ok(decode_capture_rate_settings(&source)?)
}
