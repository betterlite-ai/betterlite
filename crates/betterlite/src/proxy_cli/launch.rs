use std::collections::BTreeMap;
use std::env::current_dir;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use betterlite_config::sections::callback_settings::Settings as ConfiguredCallbacks;
use betterlite_config::types::Config;
use betterlite_server_ops::worker_options::callback_settings::CallbackSettings;
use betterlite_server_ops::worker_options::dev_reload::configure_dev_reload;
use betterlite_server_ops::worker_options::uvicorn_settings::{
    UvicornOverrides, resolve_uvicorn_settings,
};
use betterlite_server_ops::worker_options::{Backend, DirectoryMode, prometheus_directory};
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysRng};
use serde::Serialize;

use super::args::Cli;
use super::database::DatabaseSetup;
use super::deps::ports::{LifespanRunner, RealLifespanRunner};
use super::deps::{Ports, SharedWriter};
use super::error::RunError;
use super::options::Resolved;
use super::style::{GREEN, YELLOW};
use crate::lifespan::ProxyLifespanInputs;
use crate::listener_flags::listener_options;
use crate::startup_input::{LocalPortProber, PortProber, check_metrics_port, choose_port};
use crate::terminal_styling::{color, supports_color};

const SKIP_MESSAGE: &str = "LiteLLM: Setup complete. Skipping server startup as requested.";
mod backends;
pub(crate) mod lifespan;
mod worker_options;

pub(crate) struct Launch<'run> {
    pub(crate) cli: &'run Cli,
    pub(crate) resolved: &'run Resolved,
    pub(crate) environment: &'run mut BTreeMap<String, String>,
    pub(crate) ports: &'run Ports<'run>,
}

#[derive(Serialize)]
struct CallbackLists<'lists> {
    callbacks: &'lists [String],
    success_callback: &'lists [String],
    failure_callback: &'lists [String],
}

fn callback_settings(lists: &ConfiguredCallbacks) -> Result<CallbackSettings, RunError> {
    let bridge = CallbackLists {
        callbacks: &lists.callbacks,
        success_callback: &lists.success_callback,
        failure_callback: &lists.failure_callback,
    };
    let encoded = serde_json::to_string(&bridge)?;
    Ok(serde_json::from_str(&encoded)?)
}

impl Launch<'_> {
    pub(crate) async fn run(&mut self, setup: DatabaseSetup) -> Result<u8, RunError> {
        let DatabaseSetup { config, tasks } = setup;
        let _tasks = tasks;
        let mut output = self.ports.io.output.clone();
        let port = self.chosen_port()?;
        let metrics_port = self.resolved.server.prometheus_metrics_port;
        check_metrics_port(metrics_port, port)?;
        self.environment.insert(
            "NUM_WORKERS".to_owned(),
            self.resolved.server.num_workers.to_string(),
        );
        let directory = self.prepare_prometheus(&config, &mut output)?;
        if self.cli.skip_server_startup > 0 {
            writeln!(output, "{SKIP_MESSAGE}")?;
            return Ok(0);
        }
        if let Some((endpoint, folder)) = metrics_port.zip(directory.as_deref()) {
            self.start_metrics(endpoint, folder, &mut output)?;
        }
        self.serve(config, port, directory.as_deref(), &mut output)
            .await?;
        Ok(0)
    }

    fn chosen_port(&self) -> Result<u16, RunError> {
        let prober: Arc<dyn PortProber + Send + Sync> = match &self.ports.parts.prober {
            Some(prober) => Arc::clone(prober),
            None => Arc::new(LocalPortProber),
        };
        let port = self.resolved.server.port;
        self.ports.parts.random.as_ref().map_or_else(
            || {
                let mut rng =
                    StdRng::try_from_rng(&mut SysRng).map_err(|_error| RunError::Failure {
                        message: "the OS random source is unavailable".to_owned(),
                    })?;
                Ok(choose_port(port, prober.as_ref(), &mut rng))
            },
            |random| {
                let mut rng = random.lock().map_err(|_error| RunError::Failure {
                    message: "the CLI random generator lock is poisoned".to_owned(),
                })?;
                Ok(choose_port(port, prober.as_ref(), &mut *rng))
            },
        )
    }

    fn prepare_prometheus(
        &mut self,
        config: &Config,
        output: &mut SharedWriter,
    ) -> Result<Option<PathBuf>, RunError> {
        let callbacks = if self.cli.config.is_some() {
            Some(callback_settings(&config.sections.callback_settings)?)
        } else {
            None
        };
        let Some(preparation) = prometheus_directory(
            self.resolved.server.num_workers,
            callbacks.as_ref(),
            self.resolved.server.prometheus_metrics_port,
            self.environment,
            DirectoryMode::Prepare,
        )
        .map_err(|source| RunError::Failure {
            message: source.to_string(),
        })?
        else {
            return Ok(None);
        };
        let path = preparation.path.display().to_string();
        self.environment
            .insert("PROMETHEUS_MULTIPROC_DIR".to_owned(), path.clone());
        writeln!(
            output,
            "LiteLLM: {} PROMETHEUS_MULTIPROC_DIR={path}",
            preparation.action
        )?;
        Ok(Some(preparation.path))
    }

    fn start_metrics(
        &self,
        port: u16,
        directory: &Path,
        output: &mut SharedWriter,
    ) -> Result<(), RunError> {
        let host = &self.resolved.server.host;
        let metrics = self
            .ports
            .parts
            .metrics
            .as_deref()
            .ok_or(RunError::Unavailable {
                feature: "the Prometheus metrics server",
            })?;
        let pid = metrics
            .spawn(host, port, directory)
            .map_err(|source| RunError::Click {
                message: source.to_string(),
            })?;
        let message =
            format!("LiteLLM: Serving Prometheus metrics on {host}:{port}/metrics (pid {pid})");
        let line = color(GREEN, &message, supports_color(self.environment));
        writeln!(output, "{line}")?;
        Ok(())
    }

    async fn serve(
        &mut self,
        mut config: Config,
        port: u16,
        directory: Option<&Path>,
        output: &mut SharedWriter,
    ) -> Result<(), RunError> {
        let plan = if let Some(backend) = self.resolved.listener.launcher {
            Some(backends::plan(self.resolved, backend, port, directory)?)
        } else {
            self.configure_worker_options(&mut config, port, output)?;
            if self.cli.reload > 0 {
                self.configure_reload(&mut config)?;
            }
            None
        };
        let listener = listener_options(&self.resolved.listener)?;
        self.ssl_notice(output)?;
        let inputs = ProxyLifespanInputs {
            lifecycle: lifespan::inputs(self, config, port)?,
            listener,
        };
        let runner: Arc<dyn LifespanRunner> = match &self.ports.parts.lifespan {
            Some(runner) => Arc::clone(runner),
            None => Arc::new(RealLifespanRunner),
        };
        if let Some(alternate) = plan {
            let launcher = self
                .ports
                .parts
                .backends
                .as_deref()
                .ok_or(RunError::Unavailable {
                    feature: "the alternate server launchers",
                })?;
            return launcher.launch(alternate, inputs, runner).await;
        }
        runner.run(inputs).await.map_err(RunError::from)
    }

    fn configure_worker_options(
        &mut self,
        config: &mut Config,
        port: u16,
        output: &mut SharedWriter,
    ) -> Result<(), RunError> {
        let mut warnings = Vec::new();
        let overrides = UvicornOverrides {
            host: Some(self.resolved.server.host.clone()),
            port: Some(port),
            log_config: None,
            keepalive_timeout: self.resolved.listener.keepalive_timeout,
            timeout_worker_healthcheck: self.resolved.timeout_worker_healthcheck,
            max_requests: self.resolved.listener.max_requests_before_restart,
            max_requests_jitter: self.resolved.listener.max_requests_before_restart_jitter,
        };
        let settings = resolve_uvicorn_settings(
            &config.sections.worker_options_reload.worker_options,
            &overrides,
            &mut |message| warnings.push(message.to_owned()),
        )
        .map_err(|source| RunError::Failure {
            message: source.to_string(),
        })?;
        for warning in &warnings {
            let line = color(YELLOW, warning, supports_color(self.environment));
            writeln!(output, "{line}")?;
        }
        worker_options::write_environment(self.environment, &settings);
        config.sections.worker_options_reload.worker_options = settings;
        Ok(())
    }

    fn ssl_notice(&self, output: &mut SharedWriter) -> Result<(), RunError> {
        let (Some(certfile), Some(keyfile)) = (
            &self.resolved.listener.ssl_certfile_path,
            &self.resolved.listener.ssl_keyfile_path,
        ) else {
            return Ok(());
        };
        let message = format!(
            "LiteLLM Proxy: Using SSL with certfile: {} and keyfile: {}",
            certfile.display(),
            keyfile.display()
        );
        let line = color(GREEN, &message, supports_color(self.environment));
        writeln!(output, "{line}")?;
        writeln!(output)?;
        if self.resolved.listener.launcher == Some(Backend::Hypercorn)
            && self.resolved.server.ciphers.is_some()
        {
            let warning = "LiteLLM: --ciphers is not applied when using --run_hypercorn.";
            let painted = color(YELLOW, warning, supports_color(self.environment));
            writeln!(output, "{painted}\n")?;
        }
        Ok(())
    }

    fn configure_reload(&mut self, config: &mut Config) -> Result<(), RunError> {
        let cwd = current_dir()?;
        configure_dev_reload(
            &mut config.sections.worker_options_reload.dev_reload,
            &cwd,
            self.cli.config.as_deref().map(Path::new),
            &mut |message| tracing::warn!("{message}"),
        )
        .map_err(|source| RunError::Failure {
            message: source.to_string(),
        })?;
        self.environment
            .insert("LITELLM_DEV_ENV_HOT_RELOAD".to_owned(), "True".to_owned());
        Ok(())
    }
}
