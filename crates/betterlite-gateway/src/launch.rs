use std::collections::BTreeMap;
use std::num::ParseIntError;
use std::process::ExitCode;

use betterlite::proxy_cli::deps::ComponentArgs;
use betterlite_db::database_tls::pool_policy::{self, PoolSettingsError};
use betterlite_db::database_tokens::settings::{POOLED_MARKER_ENV_VAR, database_url_is_pooled};
use betterlite_db::database_urls::error::DatabaseUrlError;
use betterlite_db::database_urls::password::build_writer_url;
use betterlite_db::database_urls::scheme::validate_component_schemes;
use betterlite_db::database_urls::settings::{AuthMode, SettingsError, from_env};
use clap::Args;
use thiserror::Error;

use crate::cli::Cli;

mod tests;

const KEEPALIVE_TIMEOUT: &str = "KEEPALIVE_TIMEOUT";
const WEB_CONCURRENCY: &str = "WEB_CONCURRENCY";
// uvicorn's click command reads its options from UVICORN_<NAME> through auto_envvar_prefix
const UVICORN_TIMEOUT_KEEP_ALIVE: &str = "UVICORN_TIMEOUT_KEEP_ALIVE";
const UVICORN_WORKERS: &str = "UVICORN_WORKERS";
// uvicorn's --timeout-keep-alive default
const DEFAULT_KEEP_ALIVE_SECONDS: i64 = 5;

// no clap env or default here: KEEPALIVE_TIMEOUT, WEB_CONCURRENCY and the UVICORN_ names follow launch.py's and uvicorn's own rules in resolve
#[derive(Debug, Args)]
pub struct LaunchFlags {
    // The image supplies --workers before the operator's arguments, and Click keeps the last value.
    #[arg(
        long,
        value_name = "WORKERS",
        allow_negative_numbers = true,
        overrides_with = "workers"
    )]
    pub workers: Option<i64>,
    #[arg(
        long,
        value_name = "SECONDS",
        allow_negative_numbers = true,
        overrides_with = "timeout_keep_alive"
    )]
    pub timeout_keep_alive: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaunchSettings {
    pub keep_alive_seconds: i64,
    // false only when no flag or variable gave a value and uvicorn's default applies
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
    #[error("Invalid value for '--workers': '{value}' is not a valid integer.")]
    InvalidWorkers {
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
    // click stops a bad --timeout-keep-alive or --workers with its usage status 2, every other launch refusal exits 1
    #[must_use]
    pub fn exit_code(&self) -> ExitCode {
        match self {
            Self::InvalidKeepAlive { .. } | Self::InvalidWorkers { .. } => ExitCode::from(2),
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
    // The marker is read from os.environ, while the database settings lookup folds names.
    if token_auth
        && (!environment.contains_key(POOLED_MARKER_ENV_VAR)
            || !database_url_is_pooled(environment))
    {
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

// which launch value a parse failure names
#[derive(Debug, Clone, Copy)]
enum LaunchInteger {
    KeepAlive,
    Workers,
    WebConcurrency,
}

// uvicorn_argv puts KEEPALIVE_TIMEOUT on uvicorn's command line, and click converts the command line before the UVICORN_ names
pub fn resolve(
    flags: &LaunchFlags,
    environment: &BTreeMap<String, String>,
) -> Result<LaunchSettings, LaunchError> {
    let command_line = match flags.timeout_keep_alive {
        Some(seconds) => Some(seconds),
        None => environment
            .get(KEEPALIVE_TIMEOUT)
            .map(|value| parse_integer(value, LaunchInteger::KeepAlive))
            .transpose()?,
    };
    // click fills the absent options in uvicorn's declaration order, so UVICORN_WORKERS is read before UVICORN_TIMEOUT_KEEP_ALIVE
    let click_workers = match flags.workers {
        Some(workers) => Some(workers),
        None => uvicorn_integer(environment, UVICORN_WORKERS, LaunchInteger::Workers)?,
    };
    let keep_alive = match command_line {
        Some(seconds) => Some(seconds),
        None => uvicorn_integer(
            environment,
            UVICORN_TIMEOUT_KEEP_ALIVE,
            LaunchInteger::KeepAlive,
        )?,
    };
    Ok(LaunchSettings {
        keep_alive_seconds: keep_alive.unwrap_or(DEFAULT_KEEP_ALIVE_SECONDS),
        keep_alive_given: keep_alive.is_some(),
        workers: config_workers(click_workers, environment)?,
    })
}

// click skips an empty UVICORN_ value, as if the variable were absent
fn uvicorn_integer(
    environment: &BTreeMap<String, String>,
    name: &str,
    integer: LaunchInteger,
) -> Result<Option<i64>, LaunchError> {
    environment
        .get(name)
        .filter(|value| !value.is_empty())
        .map(|value| parse_integer(value, integer))
        .transpose()
}

// uvicorn's Config reads WEB_CONCURRENCY only when click gave no workers, through a plain int(), then `workers or 1` turns 0 into one worker
fn config_workers(
    click_workers: Option<i64>,
    environment: &BTreeMap<String, String>,
) -> Result<i64, LaunchError> {
    let requested = match (click_workers, environment.get(WEB_CONCURRENCY)) {
        (Some(workers), _) => workers,
        (None, Some(value)) => parse_integer(value, LaunchInteger::WebConcurrency)?,
        (None, None) => 1_i64,
    };
    Ok(if requested == 0_i64 { 1_i64 } else { requested })
}

// click's int type and uvicorn's int() run Python's int(), which ignores surrounding whitespace
fn parse_integer(value: &str, integer: LaunchInteger) -> Result<i64, LaunchError> {
    value.trim().parse::<i64>().map_err(|source| match integer {
        LaunchInteger::KeepAlive => LaunchError::InvalidKeepAlive {
            value: value.to_owned(),
            source,
        },
        LaunchInteger::Workers => LaunchError::InvalidWorkers {
            value: value.to_owned(),
            source,
        },
        LaunchInteger::WebConcurrency => LaunchError::InvalidWebConcurrency {
            value: value.to_owned(),
            source,
        },
    })
}

pub fn component_args<'cli>(
    cli: &'cli Cli,
    environment: &mut BTreeMap<String, String>,
) -> Result<ComponentArgs<'cli>, LaunchError> {
    check_pooler(environment)?;
    let settings = resolve(&cli.launch, environment)?;
    if settings.workers > 1_i64 {
        tracing::warn!(
            workers = settings.workers,
            "betterlite-gateway serves every request from one process, so the workers setting has no effect"
        );
    }
    // Keep os.environ references intact unless the worker settings parser would reject the overridden value.
    if let (Some(seconds), Some(value)) = (
        cli.launch.timeout_keep_alive,
        environment.get_mut(KEEPALIVE_TIMEOUT),
    ) {
        let text = value.trim();
        if !text.is_empty() && text.parse::<i64>().is_err() {
            *value = seconds.to_string();
        }
    }
    Ok(ComponentArgs {
        config: &cli.config,
        host: &cli.host,
        port: cli.port,
        keepalive_timeout: Some(settings.keep_alive_seconds),
    })
}
