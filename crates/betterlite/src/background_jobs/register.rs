use std::collections::BTreeMap;

use betterlite_config::sections::settings::{JsonValue, SettingsStore};
use rand::Rng;

use crate::background_jobs::error::BackgroundJobError;
use crate::background_jobs::inputs::BackgroundJobInputs;
use crate::background_jobs::ports::BackgroundScheduler;
use crate::cleanup_schedule::changes::CleanupScheduleState;
use crate::job_scheduler::triggers::IntervalTrigger;
use crate::job_scheduler::{JobFn, JobSpec};
use crate::scheduled_job_stagger::NextRunTime;

mod alerting;
mod finish;
mod reloads;
mod spend;
mod startup;

pub(crate) async fn register_on<R>(
    scheduler: &mut dyn BackgroundScheduler,
    inputs: &mut BackgroundJobInputs,
    rng: &mut R,
) -> Result<CleanupScheduleState, BackgroundJobError>
where
    R: Rng + Send + ?Sized,
{
    startup::register(scheduler, inputs, &mut *rng).await?;
    reloads::register(scheduler, inputs).await?;
    // The fallback URL is live after add_deployment but the send hour is a startup constant.
    let url = "PROMETHEUS_URL";
    inputs.environment.remove(url);
    if let Some(value) = inputs.current_environment.lock().await.get(url) {
        inputs.environment.insert(url.to_owned(), value.clone());
    }
    inputs.general_settings = (inputs.current_general_settings)().await;
    inputs.slack_alerting = (inputs.current_alerting)();
    alerting::register(scheduler, inputs, &mut *rng).await?;
    inputs.general_settings = (inputs.current_general_settings)().await;
    spend::register(scheduler, inputs).await?;
    // The subscriber can update retention while the first fallback report or PTU setup runs.
    inputs.general_settings = (inputs.current_general_settings)().await;
    finish::register(scheduler, inputs, &mut *rng)
}

// A general settings bool: absent or null takes the default, any other type is an error that names the key.
pub(super) fn setting_flag(
    settings: &SettingsStore,
    name: &str,
) -> Result<bool, BackgroundJobError> {
    match settings.get(name) {
        None | Some(JsonValue::Null) => Ok(false),
        Some(JsonValue::Bool(flag)) => Ok(*flag),
        Some(
            JsonValue::Number(_)
            | JsonValue::String(_)
            | JsonValue::Array(_)
            | JsonValue::Object(_),
        ) => Err(BackgroundJobError::InvalidSetting {
            name: name.to_owned(),
        }),
    }
}

// A general settings integer, falling back to its environment variable and then the LiteLLM default.
pub(super) fn setting_integer(
    settings: &SettingsStore,
    environment: &BTreeMap<String, String>,
    key: &str,
    env_name: &str,
    default: i64,
) -> Result<i64, BackgroundJobError> {
    let Some(value) = settings.get(key) else {
        return Ok(
            env_parsed::<i64>(environment, env_name, betterlite_env::number)?.unwrap_or(default),
        );
    };
    if value.is_null() {
        return Ok(
            env_parsed::<i64>(environment, env_name, betterlite_env::number)?.unwrap_or(default),
        );
    }
    let JsonValue::Number(number) = value else {
        return Err(BackgroundJobError::InvalidSetting {
            name: key.to_owned(),
        });
    };
    number
        .as_i64()
        .ok_or_else(|| BackgroundJobError::InvalidSetting {
            name: key.to_owned(),
        })
}

// The shared env parser: empty counts as unset and an unreadable value is an error naming the variable.
pub(super) fn env_parsed<T>(
    environment: &BTreeMap<String, String>,
    name: &str,
    parse: fn(&str, &str) -> Result<Option<T>, betterlite_env::EnvError>,
) -> Result<Option<T>, BackgroundJobError> {
    let Some(text) = environment.get(name) else {
        return Ok(None);
    };
    parse(name, text).map_err(|_source| BackgroundJobError::InvalidEnv {
        name: name.to_owned(),
    })
}

pub(super) fn interval_seconds(value: i64, name: &str) -> Result<u64, BackgroundJobError> {
    u64::try_from(value).map_err(|_source| BackgroundJobError::InvalidInterval {
        name: name.to_owned(),
        value,
    })
}

pub(super) fn json_text(value: &JsonValue) -> String {
    if let JsonValue::String(text) = value {
        return text.clone();
    }
    value.to_string()
}

// The shape every interval job LiteLLM adds at startup shares: replace_existing and no explicit first run.
pub(super) fn interval_spec(
    id: &str,
    seconds: u64,
    run: JobFn,
    misfire_grace_seconds: Option<u64>,
) -> JobSpec {
    JobSpec {
        id: id.to_owned(),
        trigger: Box::new(IntervalTrigger { seconds }),
        run,
        replace_existing: true,
        next_run_time: NextRunTime::Unset,
        misfire_grace_seconds,
        max_instances: None,
    }
}
