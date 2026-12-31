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
    // The plan drops Granian limits and unpaired jitter after checking presence for warnings.
    let max_requests = match backend {
        Backend::Granian => flags.max_requests_before_restart.map(|_| 0),
        Backend::Hypercorn => None,
        Backend::Gunicorn => flags
            .max_requests_before_restart
            .and_then(|value| u32::try_from(value).ok()),
    };
    // A limit outside the plan's u32 range travels with its jitter in ListenerOptions.
    let max_requests_jitter = if flags.max_requests_before_restart.is_none() {
        flags.max_requests_before_restart_jitter.map(|_| 0)
    } else {
        max_requests
            .and(flags.max_requests_before_restart_jitter)
            .and_then(|value| u32::try_from(value).ok())
    };
    launch_plan(&LaunchOptions {
        backend,
        host: resolved.server.host.clone(),
        port,
        workers: resolved.server.num_workers,
        runtime_threads: resolved.server.granian_threads,
        certfile: flags.ssl_certfile_path.clone(),
        keyfile: flags.ssl_keyfile_path.clone(),
        ciphers: resolved.server.ciphers.clone(),
        max_requests,
        max_requests_jitter,
        metrics_port: resolved.server.prometheus_metrics_port,
        prometheus_dir: directory.map(Path::to_path_buf),
    })
    .map_err(|source| RunError::Click {
        message: source.to_string(),
    })
}
