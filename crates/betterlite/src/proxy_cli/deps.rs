use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use betterlite_config::loader::startup::process_environment;
use betterlite_http::health_probe::HealthTransport;
use betterlite_server::spend::runtime::SpendRuntimeSlot;
use betterlite_server_ops::collector::server::SpendEventHandler;
use rand::rngs::StdRng;
use tokio::runtime::Builder;
use tracing_subscriber::filter::{LevelFilter, Targets};
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;
use tracing_subscriber::{fmt, reload};

use super::run_cli;
use crate::background_jobs::adapters::spend_flush::{RuntimeSpendPass, SpendBuffer};
use crate::background_jobs::adapters::spend_logs::RuntimeSpendLogs;
use crate::collector::{PendingHandler, environment_log_level};
use crate::diagnostic_commands::ProcessLauncher;
use crate::lifespan::ports::{ProxyServe, ShutdownSteps, StartupSteps};
use crate::lifespan::production::ProductionStartup;
use crate::lifespan::production::shutdown::ProductionShutdown;
use crate::startup_checks::database_tokens::EnvironmentTokens;
use crate::startup_input::PortProber;

pub mod ports;

use ports::{
    BackendLauncher, DatabaseStartupFactory, KmsDecryptor, LifespanRunner, MetricsProcess,
    NativeBackend, TokenAuthApplier, XaiLogin,
};

#[derive(Clone)]
pub struct SharedWriter {
    inner: Arc<Mutex<Box<dyn Write + Send + Sync>>>,
}

impl SharedWriter {
    #[must_use]
    pub fn new(writer: Box<dyn Write + Send + Sync>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(writer)),
        }
    }
}

impl Write for SharedWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut writer = self
            .inner
            .lock()
            .map_err(|_error| io::Error::other("the CLI output lock is poisoned"))?;
        writer.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut writer = self
            .inner
            .lock()
            .map_err(|_error| io::Error::other("the CLI output lock is poisoned"))?;
        writer.flush()
    }
}

#[derive(Clone, Default)]
pub struct OutputBuffer {
    bytes: Arc<Mutex<Vec<u8>>>,
}

impl OutputBuffer {
    #[must_use]
    pub fn text(&self) -> String {
        let Ok(bytes) = self.bytes.lock() else {
            return String::new();
        };
        String::from_utf8(bytes.clone()).unwrap_or_default()
    }
}

impl Write for OutputBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let Ok(mut bytes) = self.bytes.lock() else {
            return Err(io::Error::other("the CLI output lock is poisoned"));
        };
        bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub struct CliIo {
    pub output: SharedWriter,
    pub stderr: SharedWriter,
    // Component binaries preserve exit 1 for a reported config error and use 2 for startup failures.
    pub config_failed: AtomicBool,
}

impl CliIo {
    #[must_use]
    pub fn new(output: Box<dyn Write + Send + Sync>, stderr: Box<dyn Write + Send + Sync>) -> Self {
        Self {
            output: SharedWriter::new(output),
            stderr: SharedWriter::new(stderr),
            config_failed: AtomicBool::new(false),
        }
    }

    #[must_use]
    pub fn buffered() -> (Self, OutputBuffer, OutputBuffer) {
        let output = OutputBuffer::default();
        let stderr = OutputBuffer::default();
        let io = Self::new(Box::new(output.clone()), Box::new(stderr.clone()));
        (io, output, stderr)
    }
}

// Everything run_server reaches outside the process; a CLI caller installs the production parts
#[derive(Default)]
pub struct CliParts {
    pub health: Option<Arc<dyn HealthTransport + Send + Sync>>,
    pub processes: Option<Arc<dyn ProcessLauncher + Send + Sync>>,
    pub prober: Option<Arc<dyn PortProber + Send + Sync>>,
    pub random: Option<Arc<Mutex<StdRng>>>,
    pub xai_login: Option<Arc<dyn XaiLogin>>,
    pub kms: Option<Arc<dyn KmsDecryptor>>,
    pub tokens: Option<Arc<dyn TokenAuthApplier>>,
    pub database: Option<Arc<dyn DatabaseStartupFactory>>,
    pub metrics: Option<Arc<dyn MetricsProcess>>,
    pub backends: Option<Arc<dyn BackendLauncher>>,
    pub lifespan: Option<Arc<dyn LifespanRunner>>,
    pub startup: Option<Arc<dyn StartupSteps>>,
    pub shutdown: Option<Arc<dyn ShutdownSteps>>,
    pub serve: Option<Arc<dyn ProxyServe>>,
    pub collector_handler: Option<Arc<dyn SpendEventHandler>>,
}

pub(crate) struct Ports<'run> {
    pub(crate) io: &'run CliIo,
    pub(crate) parts: &'run CliParts,
}

// the lifespan steps every binary runs; the JSON stderr subscriber starts at LITELLM_LOG and apply_verbose_levels reloads it
#[must_use]
pub fn production_parts(serve: Arc<dyn ProxyServe>) -> CliParts {
    let level = environment_log_level(&process_environment()).unwrap_or(LevelFilter::INFO);
    let (levels, reload) = reload::Layer::new(Targets::new().with_default(level));
    let json = fmt::layer()
        .json()
        .flatten_event(true)
        .with_target(false)
        .with_writer(io::stderr);
    if let Err(error) = tracing_subscriber::registry()
        .with(levels)
        .with(json)
        .try_init()
    {
        tracing::warn!(%error, "a tracing subscriber was already installed");
    }
    let spend_runtime = SpendRuntimeSlot::default();
    CliParts {
        health: None,
        processes: None,
        prober: None,
        random: None,
        xai_login: None,
        kms: None,
        tokens: Some(Arc::new(EnvironmentTokens)),
        database: None,
        metrics: None,
        backends: Some(Arc::new(NativeBackend)),
        lifespan: None,
        startup: Some(Arc::new(
            ProductionStartup::new(reload).with_spend_runtime(Arc::clone(&spend_runtime)),
        )),
        shutdown: Some(Arc::new(spend_shutdown(&spend_runtime))),
        serve: Some(serve),
        collector_handler: Some(Arc::new(PendingHandler)),
    }
}

// stop's spend ports read the slot ProductionStartup hands to start, so stop drains the runtime start installs
fn spend_shutdown(slot: &SpendRuntimeSlot) -> ProductionShutdown {
    ProductionShutdown::new(
        Arc::new(RuntimeSpendPass {
            runtime: Arc::clone(slot),
            buffer: SpendBuffer::Redis,
        }),
        Arc::new(RuntimeSpendPass {
            runtime: Arc::clone(slot),
            buffer: SpendBuffer::Memory,
        }),
        Arc::new(RuntimeSpendLogs {
            runtime: Arc::clone(slot),
        }),
    )
}

// a component main's own flags, and the keep-alive it resolved itself, which the proxy CLI then never reads from KEEPALIVE_TIMEOUT
pub struct ComponentArgs<'args> {
    pub config: &'args Path,
    pub host: &'args str,
    pub port: u16,
    pub keepalive_timeout: Option<i64>,
}

// a gateway or backend main: its flags through the proxy CLI and the same lifespan, over the parts and environment the main built
#[cfg_attr(test, mutants::skip)]
#[must_use]
pub fn run_component(
    parts: &CliParts,
    mut environment: BTreeMap<String, String>,
    component: &ComponentArgs<'_>,
) -> ExitCode {
    let Some(path) = component.config.to_str() else {
        tracing::error!("the config path is not valid UTF-8");
        return ExitCode::FAILURE;
    };
    let port_text = component.port.to_string();
    let mut args = Vec::from(
        [
            "--config",
            path,
            "--host",
            component.host,
            "--port",
            &port_text,
        ]
        .map(str::to_owned),
    );
    // the joined spelling keeps a negative value from reading as a flag
    if let Some(seconds) = component.keepalive_timeout {
        args.push(format!("--keepalive_timeout={seconds}"));
    }
    let cli_io = CliIo::new(Box::new(io::stdout()), Box::new(io::stderr()));
    let served = Builder::new_multi_thread()
        .enable_all()
        .build()
        .map(|runtime| runtime.block_on(run_cli(&args, &mut environment, &cli_io, parts)));
    // a startup failure exits 2, as the component binaries did before they ran the lifespan
    match served {
        Ok(code) if code == ExitCode::SUCCESS => code,
        Ok(_failed) if cli_io.config_failed.load(Ordering::Relaxed) => ExitCode::FAILURE,
        Ok(_failed) => ExitCode::from(2),
        Err(error) => {
            tracing::error!(%error, "the component runtime could not be built");
            ExitCode::from(2)
        }
    }
}
