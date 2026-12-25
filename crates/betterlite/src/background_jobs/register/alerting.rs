use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::sections::settings::{JsonValue, SettingsStore};
use betterlite_server::alerting::spend_report_jobs::{FirstRunJitter, plan_spend_jobs};
use rand::Rng;
use rand::RngExt as _;

use crate::background_jobs::error::BackgroundJobError;
use crate::background_jobs::inputs::BackgroundJobInputs;
use crate::background_jobs::ports::BackgroundScheduler;
use crate::background_jobs::triggers::LocalTimeCron;
use crate::job_scheduler::{JobFn, JobSpec};
use crate::scheduled_job_stagger::{FALLBACK_STATS_JOB_ID, NextRunTime};

use super::env_parsed;

const DEFAULT_FALLBACK_STATS_HOUR: i64 = 9;

struct RngJitter<'rng, R: Rng + ?Sized> {
    rng: Mutex<&'rng mut R>,
}

impl<R: Rng + Send + ?Sized> FirstRunJitter for RngJitter<'_, R> {
    fn offset_seconds(&self, maximum: u32) -> u32 {
        let mut rng = self.rng.lock().unwrap_or_else(PoisonError::into_inner);
        rng.random_range(0..=maximum)
    }
}

pub(super) async fn register<R>(
    scheduler: &mut dyn BackgroundScheduler,
    inputs: &BackgroundJobInputs,
    rng: &mut R,
) -> Result<(), BackgroundJobError>
where
    R: Rng + Send + ?Sized,
{
    let Some(alerting) = &inputs.slack_alerting else {
        return Ok(());
    };
    let frequency = spend_report_frequency(&inputs.general_settings)?;
    let plan = {
        let jitter = RngJitter {
            rng: Mutex::new(&mut *rng),
        };
        plan_spend_jobs(frequency.as_deref(), &alerting.args, &jitter)?
    };
    alerting.spawner.spawn(plan.weekly);
    alerting.spawner.spawn(plan.monthly);
    alerting.spawner.spawn(plan.user_spend);

    if prometheus_url_set(&inputs.environment) {
        register_fallback_stats(scheduler, inputs).await?;
    }
    Ok(())
}

fn spend_report_frequency(settings: &SettingsStore) -> Result<Option<String>, BackgroundJobError> {
    match settings.get("spend_report_frequency") {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::String(text)) => Ok(Some(text.clone())),
        Some(
            JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Array(_) | JsonValue::Object(_),
        ) => Err(BackgroundJobError::InvalidSetting {
            name: "spend_report_frequency".to_owned(),
        }),
    }
}

fn prometheus_url_set(environment: &BTreeMap<String, String>) -> bool {
    environment
        .get("PROMETHEUS_URL")
        .is_some_and(|value| !value.is_empty())
}

async fn register_fallback_stats(
    scheduler: &mut dyn BackgroundScheduler,
    inputs: &BackgroundJobInputs,
) -> Result<(), BackgroundJobError> {
    let hour = env_parsed::<i64>(
        &inputs.environment,
        "PROMETHEUS_FALLBACK_STATS_SEND_TIME_HOURS",
        betterlite_env::number,
    )?
    .unwrap_or(DEFAULT_FALLBACK_STATS_HOUR);
    let local_hour = i8::try_from(hour).map_err(|_source| BackgroundJobError::InvalidValue {
        name: "PROMETHEUS_FALLBACK_STATS_SEND_TIME_HOURS".to_owned(),
        value: hour.to_string(),
    })?;
    let trigger = LocalTimeCron::daily(&inputs.timezones, "America/Los_Angeles", local_hour, 0)?;
    let factory = Arc::clone(&inputs.handles.fallback_stats);
    let tick: JobFn = factory(Arc::clone(&inputs.spend_lock));
    scheduler.insert_job(JobSpec {
        id: FALLBACK_STATS_JOB_ID.to_owned(),
        trigger: Box::new(trigger),
        run: Arc::clone(&tick),
        replace_existing: true,
        next_run_time: NextRunTime::Unset,
        misfire_grace_seconds: None,
        max_instances: None,
    })?;
    tick().await;
    Ok(())
}
