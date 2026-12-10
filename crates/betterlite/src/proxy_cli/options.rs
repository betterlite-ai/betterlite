use std::collections::BTreeMap;
use std::fmt::Display;
use std::path::PathBuf;
use std::str::FromStr;

use betterlite_server_ops::worker_options::Backend;

use super::args::Cli;
use super::error::RunError;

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
    pub(crate) ssl_keyfile_path: Option<PathBuf>,
    pub(crate) ssl_certfile_path: Option<PathBuf>,
    pub(crate) ciphers: Option<String>,
    pub(crate) prometheus_metrics_port: Option<u16>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct WorkerOptions {
    pub(crate) keepalive_timeout: Option<i64>,
    pub(crate) timeout_worker_healthcheck: Option<i64>,
    pub(crate) max_requests_before_restart: Option<i64>,
    pub(crate) max_requests_jitter: Option<i64>,
}

#[derive(Debug, Clone)]
pub(crate) struct Resolved {
    pub(crate) server: ServerOptions,
    pub(crate) worker: WorkerOptions,
    pub(crate) api_version: String,
    pub(crate) debug: bool,
    pub(crate) detailed_debug: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ServerKind {
    Uvicorn,
    Alternate(Backend),
}

// click names these flags one at a time; the run_server branches read the first one set
#[must_use]
pub(crate) const fn server_kind(cli: &Cli) -> ServerKind {
    if cli.run_gunicorn > 0 {
        return ServerKind::Alternate(Backend::Gunicorn);
    }
    if cli.run_hypercorn > 0 {
        return ServerKind::Alternate(Backend::Hypercorn);
    }
    if cli.run_granian > 0 {
        return ServerKind::Alternate(Backend::Granian);
    }
    ServerKind::Uvicorn
}

pub(crate) fn resolve(
    cli: &Cli,
    environment: &BTreeMap<String, String>,
) -> Result<Resolved, RunError> {
    // B4176 has no concurrency limit to hand the server, so the value is checked and dropped
    let concurrency = flag_then_env(cli.limit_concurrency, environment, "LIMIT_CONCURRENCY")?;
    let _checked = positive(concurrency, "--limit_concurrency")?;
    let server = server_options(cli, environment)?;
    let worker = worker_options(cli, environment)?;
    let api_version = cli
        .api_version
        .clone()
        .unwrap_or_else(|| DEFAULT_API_VERSION.to_owned());
    let debug = cli.debug > 0 || env_bool(environment, "DEBUG")?;
    let detailed_debug = cli.detailed_debug > 0 || env_bool(environment, "DETAILED_DEBUG")?;
    Ok(Resolved {
        server,
        worker,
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
    let port = flag_then_env(cli.port, environment, "PORT")?.unwrap_or(DEFAULT_PORT);
    let num_workers = resolve_num_workers(cli, environment)?;
    let granian_threads = positive(
        flag_then_env(cli.granian_threads, environment, "GRANIAN_RUNTIME_THREADS")?,
        "--granian_threads",
    )?;
    let ssl_keyfile_path = optional_path(
        cli.ssl_keyfile_path.as_ref(),
        environment,
        "SSL_KEYFILE_PATH",
    );
    let ssl_certfile_path = optional_path(
        cli.ssl_certfile_path.as_ref(),
        environment,
        "SSL_CERTFILE_PATH",
    );
    let prometheus_metrics_port = positive(
        flag_then_env(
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
        ssl_keyfile_path,
        ssl_certfile_path,
        ciphers: cli.ciphers.clone(),
        prometheus_metrics_port,
    })
}

fn worker_options(
    cli: &Cli,
    environment: &BTreeMap<String, String>,
) -> Result<WorkerOptions, RunError> {
    let keepalive_timeout = flag_then_env(cli.keepalive_timeout, environment, "KEEPALIVE_TIMEOUT")?;
    let timeout_worker_healthcheck = flag_then_env(
        cli.timeout_worker_healthcheck,
        environment,
        "TIMEOUT_WORKER_HEALTHCHECK",
    )?;
    let max_requests_before_restart = flag_then_env(
        cli.max_requests_before_restart,
        environment,
        "MAX_REQUESTS_BEFORE_RESTART",
    )?;
    let max_requests_jitter = flag_then_env(
        cli.max_requests_jitter,
        environment,
        "MAX_REQUESTS_BEFORE_RESTART_JITTER",
    )?;
    Ok(WorkerOptions {
        keepalive_timeout,
        timeout_worker_healthcheck,
        max_requests_before_restart,
        max_requests_jitter,
    })
}

fn resolve_num_workers(cli: &Cli, environment: &BTreeMap<String, String>) -> Result<u32, RunError> {
    let workers = flag_then_env(cli.num_workers, environment, "NUM_WORKERS")?;
    let fallback = env_number(environment, DEFAULT_WORKERS_VARIABLE)?;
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

fn flag_then_env<T>(
    flag: Option<T>,
    environment: &BTreeMap<String, String>,
    name: &str,
) -> Result<Option<T>, RunError>
where
    T: FromStr,
{
    if let Some(value) = flag {
        return Ok(Some(value));
    }
    env_number(environment, name)
}

fn env_number<T>(environment: &BTreeMap<String, String>, name: &str) -> Result<Option<T>, RunError>
where
    T: FromStr,
{
    let Some(text) = environment.get(name) else {
        return Ok(None);
    };
    match betterlite_env::number::<T>(name, text) {
        Ok(value) => Ok(Some(value)),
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
