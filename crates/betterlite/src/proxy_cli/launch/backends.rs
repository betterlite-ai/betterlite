use std::path::Path;

use betterlite_server::server::listener::ListenerOptions;
use betterlite_server_ops::worker_options::{Backend, LaunchOptions, launch_plan};

use super::Launch;
use crate::proxy_cli::error::RunError;

pub(super) async fn launch(
    launch: &Launch<'_>,
    backend: Backend,
    port: u16,
    directory: Option<&Path>,
    listener: ListenerOptions,
) -> Result<(), RunError> {
    let resolved = launch.resolved;
    let worker = &resolved.worker;
    let plan = launch_plan(&LaunchOptions {
        backend,
        host: resolved.server.host.clone(),
        port,
        workers: resolved.server.num_workers,
        runtime_threads: resolved.server.granian_threads,
        certfile: resolved.server.ssl_certfile_path.clone(),
        keyfile: resolved.server.ssl_keyfile_path.clone(),
        ciphers: resolved.server.ciphers.clone(),
        max_requests: worker
            .max_requests_before_restart
            .and_then(|value| u32::try_from(value).ok()),
        max_requests_jitter: worker
            .max_requests_jitter
            .and_then(|value| u32::try_from(value).ok()),
        metrics_port: resolved.server.prometheus_metrics_port,
        prometheus_dir: directory.map(Path::to_path_buf),
    })
    .map_err(|source| RunError::Click {
        message: source.to_string(),
    })?;
    let launcher = launch
        .ports
        .parts
        .backends
        .as_deref()
        .ok_or(RunError::Unavailable {
            feature: "the alternate server launchers",
        })?;
    launcher
        .launch(plan, listener)
        .await
        .map_err(RunError::from)
}
