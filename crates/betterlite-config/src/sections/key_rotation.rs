#[path = "key_rotation/tests.rs"]
mod tests;

use betterlite_env::{EnvError, flag, number};
use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;

pub const ENABLED_VARIABLE: &str = "LITELLM_KEY_ROTATION_ENABLED";
pub const CHECK_INTERVAL_VARIABLE: &str = "LITELLM_KEY_ROTATION_CHECK_INTERVAL_SECONDS";
pub const LOCK_TTL_VARIABLE: &str = "LITELLM_KEY_ROTATION_LOCK_TTL_SECONDS";
pub const GRACE_PERIOD_VARIABLE: &str = "LITELLM_KEY_ROTATION_GRACE_PERIOD";

pub const DEFAULT_CHECK_INTERVAL_SECONDS: i64 = 86400;
pub const DEFAULT_LOCK_TTL_SECONDS: i64 = 600;
pub const MINIMUM_LOCK_TTL_SECONDS: i64 = 300;

// An environment-only section keeps a skipped unit so the YAML loader still sees a map.
#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(skip)]
    _unused: (),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub enabled: bool,
    pub check_interval_seconds: i64,
    pub lock_ttl_seconds: i64,
    pub grace_period: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            check_interval_seconds: DEFAULT_CHECK_INTERVAL_SECONDS,
            lock_ttl_seconds: DEFAULT_LOCK_TTL_SECONDS,
            grace_period: None,
        }
    }
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        Ok(Settings {
            // docs/compatibility.md: the shared env parser reads true/false, 1/0 and yes/no/on/off, and other text stops startup
            enabled: match lookup.lookup(ENABLED_VARIABLE) {
                Some(value) => flag(ENABLED_VARIABLE, &value)?.unwrap_or(false),
                None => false,
            },
            check_interval_seconds: import_integer(
                lookup.lookup(CHECK_INTERVAL_VARIABLE),
                CHECK_INTERVAL_VARIABLE,
                DEFAULT_CHECK_INTERVAL_SECONDS,
            )?,
            // the job clamps the configured TTL to at least 300 seconds when it acquires the lock
            lock_ttl_seconds: import_integer(
                lookup.lookup(LOCK_TTL_VARIABLE),
                LOCK_TTL_VARIABLE,
                DEFAULT_LOCK_TTL_SECONDS,
            )?
            .max(MINIMUM_LOCK_TTL_SECONDS),
            // the scheduled request sends LITELLM_KEY_ROTATION_GRACE_PERIOD or None, and "" is None
            grace_period: lookup
                .lookup(GRACE_PERIOD_VARIABLE)
                .filter(|value| !value.is_empty()),
        })
    }
}

// int(os.getenv(name, default)) runs at import: unset keeps the default, and empty or noninteger text stops startup
fn import_integer(value: Option<String>, name: &str, default: i64) -> Result<i64, ConfigError> {
    let Some(text) = value else {
        return Ok(default);
    };
    if text.trim().is_empty() {
        return Err(ConfigError::Environment {
            source: EnvError::Number {
                name: name.to_owned(),
            },
        });
    }
    Ok(number::<i64>(name, &text)?.unwrap_or(default))
}
