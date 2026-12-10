use std::path::Path;

use betterlite_server_ops::worker_options::{Backend, LaunchOptions, launch_plan};

use crate::proxy_cli::deps::CliParts;
use crate::proxy_cli::error::RunError;
use crate::proxy_cli::options::Resolved;

pub(super) async fn launch(
    parts: &CliParts,
    resolved: &Resolved,
    backend: Backend,
    port: u16,
    directory: Option<&Path>,
) -> Result<(), RunError> {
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
            .max_requests_before_restart_jitter
            .and_then(|value| u32::try_from(value).ok()),
        metrics_port: resolved.server.prometheus_metrics_port,
        prometheus_dir: directory.map(Path::to_path_buf),
    })
    .map_err(|source| RunError::Click {
        message: source.to_string(),
    })?;
    let launcher = parts.backends.as_deref().ok_or(RunError::Unavailable {
        feature: "the alternate server launchers",
    })?;
    launcher.launch(plan).await.map_err(RunError::Port)
}
