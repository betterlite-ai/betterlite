use std::collections::BTreeMap;
use std::num::ParseIntError;
use std::process::ExitCode;

use betterlite_db::database_tls::pool_policy::{self, PoolSettingsError};
use betterlite_db::database_tokens::settings::database_url_is_pooled;
use betterlite_db::database_urls::error::DatabaseUrlError;
use betterlite_db::database_urls::password::build_writer_url;
use betterlite_db::database_urls::scheme::validate_component_schemes;
use betterlite_db::database_urls::settings::{AuthMode, SettingsError, from_env};
use clap::Args;
use thiserror::Error;

mod tests;

const KEEPALIVE_TIMEOUT: &str = "KEEPALIVE_TIMEOUT";
const WEB_CONCURRENCY: &str = "WEB_CONCURRENCY";
// uvicorn's --timeout-keep-alive default
const DEFAULT_KEEP_ALIVE_SECONDS: i64 = 5;

// no clap env or default here: KEEPALIVE_TIMEOUT and WEB_CONCURRENCY follow launch.py's and uvicorn's own rules in resolve
#[derive(Debug, Args)]
pub struct LaunchFlags {
    #[arg(long, value_name = "WORKERS", allow_negative_numbers = true)]
    pub workers: Option<i64>,
    #[arg(long, value_name = "SECONDS", allow_negative_numbers = true)]
    pub timeout_keep_alive: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaunchSettings {
    pub keep_alive_seconds: i64,
    // uvicorn_argv hands uvicorn the flag only when the flag or KEEPALIVE_TIMEOUT gave a value
    pub keep_alive_given: bool,
    pub workers: i64,
}

// the database errors name variables and never their values, so no URL or password reaches the log line
#[derive(Debug, Error)]
pub enum LaunchError {
    #[error(transparent)]
    Settings(#[from] SettingsError),
    #[error(transparent)]
    Url(#[from] DatabaseUrlError),
    #[error(transparent)]
    Pool(#[from] PoolSettingsError),
    #[error(
        "in-container pgbouncer could not start: LITELLM_PGBOUNCER_ENABLED is set but no DATABASE_URL could be assembled"
    )]
    PoolerWithoutDatabase,
    #[error("Invalid value for '--timeout-keep-alive': '{value}' is not a valid integer.")]
    InvalidKeepAlive {
        value: String,
        #[source]
        source: ParseIntError,
    },
    #[error("environment variable WEB_CONCURRENCY is not a valid integer: '{value}'")]
    InvalidWebConcurrency {
        value: String,
        #[source]
        source: ParseIntError,
    },
}

impl LaunchError {
    // click stops a bad --timeout-keep-alive with its usage status 2, every other launch refusal exits 1
    #[must_use]
    pub fn exit_code(&self) -> ExitCode {
        match self {
            Self::InvalidKeepAlive { .. } => ExitCode::from(2),
            Self::Settings(_)
            | Self::Url(_)
            | Self::Pool(_)
            | Self::PoolerWithoutDatabase
            | Self::InvalidWebConcurrency { .. } => ExitCode::FAILURE,
        }
    }
}

// launch.py's pool_database_url after apply_to_env, which runs the scheme guard first and writes DATABASE_URL only when it assembled one
pub fn check_pooler(environment: &BTreeMap<String, String>) -> Result<(), LaunchError> {
    let settings = from_env(environment)?;
    validate_component_schemes(&settings)?;
    let pool = pool_policy::from_env(environment)?;
    if !pool.settings.enabled {
        return Ok(());
    }
    let token_auth = settings.iam_token_db_auth || settings.azure_postgresql_auth;
    // under token auth LiteLLM mints the writer URL itself, unless the marker says DATABASE_URL is already the pooled one
    if token_auth && !database_url_is_pooled(environment) {
        return Ok(());
    }
    // launch.py tests os.environ for the exact name, so an empty DATABASE_URL counts and a lowercase database_url does not
    if environment.contains_key("DATABASE_URL") {
        return Ok(());
    }
    if !token_auth && build_writer_url(&settings, AuthMode::Password)?.is_some() {
        return Ok(());
    }
    Err(LaunchError::PoolerWithoutDatabase)
}

pub fn resolve(
    flags: &LaunchFlags,
    environment: &BTreeMap<String, String>,
) -> Result<LaunchSettings, LaunchError> {
    let (keep_alive_seconds, keep_alive_given) =
        match (flags.timeout_keep_alive, environment.get(KEEPALIVE_TIMEOUT)) {
            (Some(seconds), _) => (seconds, true),
            (None, Some(value)) => {
                let seconds = value.trim().parse::<i64>().map_err(|source| {
                    LaunchError::InvalidKeepAlive {
                        value: value.clone(),
                        source,
                    }
                })?;
                (seconds, true)
            }
            (None, None) => (DEFAULT_KEEP_ALIVE_SECONDS, false),
        };
    let requested =
        match (flags.workers, environment.get(WEB_CONCURRENCY)) {
            (Some(workers), _) => workers,
            (None, Some(value)) => value.trim().parse::<i64>().map_err(|source| {
                LaunchError::InvalidWebConcurrency {
                    value: value.clone(),
                    source,
                }
            })?,
            (None, None) => 1_i64,
        };
    // uvicorn's `workers or 1` turns 0 into one worker
    let workers = if requested == 0_i64 { 1_i64 } else { requested };
    Ok(LaunchSettings {
        keep_alive_seconds,
        keep_alive_given,
        workers,
    })
}
