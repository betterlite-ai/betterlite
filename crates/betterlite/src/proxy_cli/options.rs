use std::collections::BTreeMap;
use std::fmt::Display;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::str::FromStr;

use betterlite_server_ops::worker_options::Backend;

use super::args::Cli;
use super::error::RunError;
use crate::listener_flags::ListenerFlags;

pub(crate) const DEFAULT_HOST: &str = "0.0.0.0";
pub(crate) const DEFAULT_PORT: u16 = 4_000;
pub(crate) const DEFAULT_WORKERS: u32 = 1;
pub(crate) const DEFAULT_API_VERSION: &str = "2025-02-01-preview";
pub(crate) const DEFAULT_WORKERS_VARIABLE: &str = "DEFAULT_NUM_WORKERS_LITELLM_PROXY";

#[derive(Debug, Clone)]
pub(crate) struct ServerOptions {
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) num_workers: u32,
    pub(crate) granian_threads: Option<u32>,
    pub(crate) ciphers: Option<String>,
    pub(crate) prometheus_metrics_port: Option<u16>,
}

#[derive(Debug, Clone)]
pub(crate) struct Resolved {
    pub(crate) server: ServerOptions,
    pub(crate) listener: ListenerFlags,
    pub(crate) timeout_worker_healthcheck: Option<i64>,
    pub(crate) api_version: String,
    pub(crate) debug: bool,
    pub(crate) detailed_debug: bool,
}

// click names these flags one at a time; the run_server branches read the first one set
#[must_use]
const fn launcher(cli: &Cli) -> Option<Backend> {
    if cli.run_gunicorn > 0 {
        return Some(Backend::Gunicorn);
    }
    if cli.run_hypercorn > 0 {
        return Some(Backend::Hypercorn);
    }
    if cli.run_granian > 0 {
        return Some(Backend::Granian);
    }
    None
}

pub(crate) fn resolve(
    cli: &Cli,
    environment: &BTreeMap<String, String>,
) -> Result<Resolved, RunError> {
    let listener = ListenerFlags::from_cli(cli, environment)?;
    let server = server_options(cli, environment)?;
    let timeout_worker_healthcheck = number_option(
        cli.timeout_worker_healthcheck,
        environment,
        "TIMEOUT_WORKER_HEALTHCHECK",
    )?;
    let api_version = cli
        .api_version
        .clone()
        .unwrap_or_else(|| DEFAULT_API_VERSION.to_owned());
    let debug = cli.debug > 0 || env_bool(environment, "DEBUG")?;
    let detailed_debug = cli.detailed_debug > 0 || env_bool(environment, "DETAILED_DEBUG")?;
    Ok(Resolved {
        server,
        listener,
        timeout_worker_healthcheck,
        api_version,
        debug,
        detailed_debug,
    })
}

fn server_options(
    cli: &Cli,
    environment: &BTreeMap<String, String>,
) -> Result<ServerOptions, RunError> {
    let host = cli
        .host
        .clone()
        .or_else(|| env_text(environment, "HOST"))
        .unwrap_or_else(|| DEFAULT_HOST.to_owned());
    let port = number_option(cli.port, environment, "PORT")?.unwrap_or(DEFAULT_PORT);
    let num_workers = resolve_num_workers(cli, environment)?;
    let granian_threads = positive(
        number_option(cli.granian_threads, environment, "GRANIAN_RUNTIME_THREADS")?,
        "--granian_threads",
    )?;
    let prometheus_metrics_port = positive(
        number_option(
            cli.prometheus_metrics_port,
            environment,
            "PROMETHEUS_METRICS_PORT",
        )?,
        "--prometheus_metrics_port",
    )?;
    Ok(ServerOptions {
        host,
        port,
        num_workers,
        granian_threads,
        ciphers: cli.ciphers.clone(),
        prometheus_metrics_port,
    })
}

impl ListenerFlags {
    pub fn from_cli(cli: &Cli, environment: &BTreeMap<String, String>) -> Result<Self, RunError> {
        let concurrency = number_option(cli.limit_concurrency, environment, "LIMIT_CONCURRENCY")?;
        let limit_concurrency = concurrency.map(|value| {
            usize::try_from(value).ok().and_then(NonZeroUsize::new).ok_or_else(|| RunError::Usage {
                message: format!("Invalid value for '--limit_concurrency': {value} is not in the range x>=1"),
            })
        }).transpose()?;
        Ok(Self {
            launcher: launcher(cli),
            keepalive_timeout: number_option(
                cli.keepalive_timeout,
                environment,
                "KEEPALIVE_TIMEOUT",
            )?,
            limit_concurrency,
            max_requests_before_restart: number_option(
                cli.max_requests_before_restart,
                environment,
                "MAX_REQUESTS_BEFORE_RESTART",
            )?,
            max_requests_before_restart_jitter: number_option(
                cli.max_requests_jitter,
                environment,
                "MAX_REQUESTS_BEFORE_RESTART_JITTER",
            )?,
            ssl_certfile_path: optional_path(
                cli.ssl_certfile_path.as_ref(),
                environment,
                "SSL_CERTFILE_PATH",
            ),
            ssl_keyfile_path: optional_path(
                cli.ssl_keyfile_path.as_ref(),
                environment,
                "SSL_KEYFILE_PATH",
            ),
        })
    }
}

fn resolve_num_workers(cli: &Cli, environment: &BTreeMap<String, String>) -> Result<u32, RunError> {
    let workers = number_option(cli.num_workers, environment, "NUM_WORKERS")?;
    let fallback = number_option(None, environment, DEFAULT_WORKERS_VARIABLE)?;
    Ok(workers.or(fallback).unwrap_or(DEFAULT_WORKERS))
}

fn optional_path(
    flag: Option<&PathBuf>,
    environment: &BTreeMap<String, String>,
    name: &str,
) -> Option<PathBuf> {
    flag.cloned()
        .or_else(|| env_text(environment, name).map(PathBuf::from))
}

fn env_text(environment: &BTreeMap<String, String>, name: &str) -> Option<String> {
    environment
        .get(name)
        .filter(|value| !value.is_empty())
        .cloned()
}

fn positive<T>(value: Option<T>, flag: &str) -> Result<Option<T>, RunError>
where
    T: Copy + Default + Display + PartialEq,
{
    if value == Some(T::default()) {
        return Err(RunError::Usage {
            message: format!(
                "Invalid value for '{flag}': {} is not in the range x>=1",
                T::default()
            ),
        });
    }
    Ok(value)
}

fn number_option<T>(
    option: Option<T>,
    environment: &BTreeMap<String, String>,
    name: &str,
) -> Result<Option<T>, RunError>
where
    T: FromStr,
{
    if let Some(value) = option {
        return Ok(Some(value));
    }
    let Some(text) = environment.get(name) else {
        return Ok(None);
    };
    match betterlite_env::number::<T>(name, text) {
        Ok(value) => Ok(value),
        Err(_source) => Err(RunError::Usage {
            message: format!("environment variable {name} is not a valid value"),
        }),
    }
}

fn env_bool(environment: &BTreeMap<String, String>, name: &str) -> Result<bool, RunError> {
    let Some(text) = environment.get(name) else {
        return Ok(false);
    };
    betterlite_env::flag(name, text)
        .map(Option::unwrap_or_default)
        .map_err(|_source| RunError::Usage {
            message: format!("environment variable {name} must be a bool"),
        })
}
