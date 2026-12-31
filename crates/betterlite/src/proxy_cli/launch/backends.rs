use std::path::Path;

use betterlite_server_ops::worker_options::{Backend, LaunchOptions, LaunchPlan, launch_plan};

use crate::proxy_cli::error::RunError;
use crate::proxy_cli::options::Resolved;

pub(super) fn plan(
    resolved: &Resolved,
    backend: Backend,
    port: u16,
    directory: Option<&Path>,
) -> Result<LaunchPlan, RunError> {
    let flags = &resolved.listener;
    launch_plan(&LaunchOptions {
        backend,
        host: resolved.server.host.clone(),
        port,
        workers: resolved.server.num_workers,
        runtime_threads: resolved.server.granian_threads,
        certfile: flags.ssl_certfile_path.clone(),
        keyfile: flags.ssl_keyfile_path.clone(),
        ciphers: resolved.server.ciphers.clone(),
        max_requests: flags
            .max_requests_before_restart
            .and_then(|value| u32::try_from(value).ok()),
        max_requests_jitter: flags
            .max_requests_jitter
            .and_then(|value| u32::try_from(value).ok()),
        metrics_port: resolved.server.prometheus_metrics_port,
        prometheus_dir: directory.map(Path::to_path_buf),
    })
    .map_err(|source| RunError::Click {
        message: source.to_string(),
    })
}
