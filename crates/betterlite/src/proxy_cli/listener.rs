use std::collections::BTreeMap;
use std::io::Write as _;
use std::iter::once;

use betterlite_server::server::listener::ListenerOptions;
use betterlite_server_ops::worker_options::Backend;
use clap::Parser as _;
use thiserror::Error;

use super::args::Cli;
use super::deps::SharedWriter;
use super::error::RunError;
use super::launch::Launch;
use super::options::{Resolved, ServerKind, resolve, server_kind};
use super::style::YELLOW;
use crate::listener_flags::{ListenerFlags, listener_options};
use crate::terminal_styling::{color, supports_color};

// worded like B4177's --run_granian warning; rustls takes no OpenSSL cipher string
const HYPERCORN_CIPHERS: &str = "LiteLLM: --ciphers is not applied when using --run_hypercorn.";

#[derive(Debug, Error)]
pub enum ListenerArgsError {
    #[error("{message}")]
    Parse { message: String },
    #[error("{message}")]
    Resolve { message: String },
}

impl ListenerFlags {
    #[must_use]
    pub(crate) fn new(cli: &Cli, resolved: &Resolved) -> Self {
        let launcher = match server_kind(cli) {
            ServerKind::Uvicorn => None,
            ServerKind::Alternate(backend) => Some(backend),
        };
        let worker = &resolved.worker;
        Self {
            launcher,
            keepalive_timeout: worker.keepalive_timeout,
            limit_concurrency: worker.limit_concurrency,
            max_requests_before_restart: worker.max_requests_before_restart,
            max_requests_jitter: worker.max_requests_jitter,
            ssl_certfile_path: resolved.server.ssl_certfile_path.clone(),
            ssl_keyfile_path: resolved.server.ssl_keyfile_path.clone(),
        }
    }
}

// argv and env the way run_cli reads them, up to the listener flags
pub fn parse(
    args: &[String],
    environment: &BTreeMap<String, String>,
) -> Result<ListenerFlags, ListenerArgsError> {
    let command_line = once("litellm".to_owned()).chain(args.iter().cloned());
    let cli = Cli::try_parse_from(command_line).map_err(|source| ListenerArgsError::Parse {
        message: source.to_string(),
    })?;
    let resolved = resolve(&cli, environment).map_err(|source| ListenerArgsError::Resolve {
        message: source.to_string(),
    })?;
    Ok(ListenerFlags::new(&cli, &resolved))
}

// a ListenerFlagsError ends the start with exit 1 before any launcher or lifespan step runs
pub(crate) fn launch_listener(
    launch: &Launch<'_>,
    output: &mut SharedWriter,
) -> Result<ListenerOptions, RunError> {
    let flags = ListenerFlags::new(launch.cli, launch.resolved);
    let options = listener_options(&flags).map_err(|source| RunError::Failure {
        message: source.to_string(),
    })?;
    let ciphers = launch.resolved.server.ciphers.is_some();
    if flags.launcher == Some(Backend::Hypercorn) && options.tls.is_some() && ciphers {
        let line = color(
            YELLOW,
            HYPERCORN_CIPHERS,
            supports_color(launch.environment),
        );
        writeln!(output, "{line}")?;
    }
    Ok(options)
}
