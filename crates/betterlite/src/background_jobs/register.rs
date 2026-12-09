use std::collections::BTreeMap;

use betterlite_config::sections::settings::{JsonValue, SettingsStore};
use rand::Rng;

use crate::background_jobs::error::BackgroundJobError;
use crate::background_jobs::inputs::BackgroundJobInputs;
use crate::background_jobs::ports::BackgroundScheduler;

mod alerting;
mod finish;
mod reloads;
mod spend;
mod startup;

pub(crate) async fn register_on<R>(
    scheduler: &mut dyn BackgroundScheduler,
    inputs: &BackgroundJobInputs,
    rng: &mut R,
) -> Result<(), BackgroundJobError>
where
    R: Rng + Send + ?Sized,
{
    startup::register(scheduler, inputs, &mut *rng).await?;
    reloads::register(scheduler, inputs).await?;
    alerting::register(scheduler, inputs, &mut *rng).await?;
    spend::register(scheduler, inputs).await?;
    finish::register(scheduler, inputs, &mut *rng)?;
    Ok(())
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
    match settings.get(key) {
        None | Some(JsonValue::Null) => env_integer(environment, env_name, default),
        Some(JsonValue::Number(number)) => {
            number
                .as_i64()
                .ok_or_else(|| BackgroundJobError::InvalidSetting {
                    name: key.to_owned(),
                })
        }
        Some(
            JsonValue::Bool(_) | JsonValue::String(_) | JsonValue::Array(_) | JsonValue::Object(_),
        ) => Err(BackgroundJobError::InvalidSetting {
            name: key.to_owned(),
        }),
    }
}

pub(super) fn env_integer(
    environment: &BTreeMap<String, String>,
    name: &str,
    default: i64,
) -> Result<i64, BackgroundJobError> {
    let Some(text) = environment.get(name) else {
        return Ok(default);
    };
    betterlite_env::number::<i64>(name, text)
        .map(|value| value.unwrap_or(default))
        .map_err(|_source| BackgroundJobError::InvalidEnv {
            name: name.to_owned(),
        })
}

// The shared env parser: empty counts as unset and an unreadable value is an error naming the variable.
pub(super) fn env_flag(
    environment: &BTreeMap<String, String>,
    name: &str,
) -> Result<Option<bool>, BackgroundJobError> {
    let Some(text) = environment.get(name) else {
        return Ok(None);
    };
    betterlite_env::flag(name, text).map_err(|_source| BackgroundJobError::InvalidEnv {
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
    match value {
        JsonValue::String(text) => text.clone(),
        other => other.to_string(),
    }
}
