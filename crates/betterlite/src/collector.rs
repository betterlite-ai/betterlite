use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;
use std::{error::Error, time::Duration};

use async_trait::async_trait;
use betterlite_config::collector::{
    AddressError, CollectorAddress, CollectorSettings, SettingsError, load_collector_settings,
    parse_collector_address,
};
use betterlite_db::database_diagnostics::level::{LogLevel, parse_level};
use betterlite_db::database_tls::pool_policy::{self, PoolEnvironment, PoolSettingsError};
use betterlite_db::database_urls::error::DatabaseUrlError;
use betterlite_db::database_urls::password::{build_reader_url, build_writer_url};
use betterlite_db::database_urls::settings::{
    AuthMode, DatabaseUrlSettings, SettingsError as DatabaseSettingsError,
    from_env as database_url_settings,
};
use betterlite_server_ops::collector::server::{
    CollectorError, CollectorReport, SpendEventConsumer, SpendEventError, SpendEventHandler,
};
use clap::{CommandFactory as _, Parser, Subcommand, error::ErrorKind};
use futures_util::future::select;
use secrecy::{ExposeSecret as _, SecretString};
use thiserror::Error;
use tracing_subscriber::filter::LevelFilter;

#[cfg(unix)]
use tokio::signal::unix::{SignalKind, signal};

pub mod database_env;
pub mod lifespan;

mod tests;

pub const COLLECTOR_JOB_ROLE: &str = "collector";

#[derive(Debug, Parser)]
#[command(version)]
pub struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    #[arg(short, long)]
    config: Option<PathBuf>,
    #[arg(long, env = "HOST", default_value = "0.0.0.0")]
    host: String,
    #[arg(long, env = "PORT", default_value_t = 4000)]
    port: u16,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    Collector {
        #[arg(long)]
        address: Option<String>,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum Invocation {
    Serve {
        config: PathBuf,
        host: String,
        port: u16,
    },
    Collector {
        address: Option<String>,
    },
    MissingConfig,
}

#[must_use]
pub fn invocation(cli: Cli) -> Invocation {
    match (cli.command, cli.config) {
        (Some(Command::Collector { address }), _) => Invocation::Collector { address },
        (None, Some(config)) => Invocation::Serve {
            config,
            host: cli.host,
            port: cli.port,
        },
        (None, None) => Invocation::MissingConfig,
    }
}

#[must_use]
pub fn missing_config_error() -> clap::Error {
    Cli::command().error(
        ErrorKind::MissingRequiredArgument,
        "the following required arguments were not provided:\n  --config <CONFIG>",
    )
}

#[derive(Debug, Error)]
pub enum LifecycleError {
    #[error("proxy startup failed: {source}")]
    Startup {
        #[source]
        source: Box<dyn Error + Send + Sync>,
    },
    #[error("proxy shutdown failed: {source}")]
    Shutdown {
        #[source]
        source: Box<dyn Error + Send + Sync>,
    },
}

// The collector runs the proxy's startup and shutdown without the HTTP listener; B8613 backs this port.
#[async_trait]
pub trait CollectorLifecycle: Send + Sync {
    async fn startup(&mut self) -> Result<(), LifecycleError>;

    async fn shutdown(&mut self) -> Result<(), LifecycleError>;
}

#[derive(Debug, Error)]
pub enum CollectorRunError {
    #[error(transparent)]
    Lifecycle(#[from] LifecycleError),
    #[error(transparent)]
    Consumer(#[from] CollectorError),
}

// proxy_startup_event's async with has no finally, so a serving error skips the shutdown after its yield
pub async fn run_collector<L, Stop>(
    lifecycle: &mut L,
    handler: Arc<dyn SpendEventHandler>,
    bootstrap: &CollectorBootstrap,
    stop: Stop,
) -> Result<CollectorReport, CollectorRunError>
where
    L: CollectorLifecycle,
    Stop: Future<Output = ()>,
{
    lifecycle.startup().await?;
    let report = SpendEventConsumer::new(handler)
        .run(&bootstrap.address, bootstrap.drain_timeout, stop)
        .await?;
    lifecycle.shutdown().await?;
    Ok(report)
}

// B8613 replaces this with LifespanCollector, backed by B8374's startup and shutdown steps.
pub struct PendingLifecycle;

#[derive(Debug, Error)]
#[error("the proxy lifespan is not wired into the collector yet (B8613)")]
pub struct PendingLifecycleError;

#[async_trait]
impl CollectorLifecycle for PendingLifecycle {
    async fn startup(&mut self) -> Result<(), LifecycleError> {
        Err(LifecycleError::Startup {
            source: Box::new(PendingLifecycleError),
        })
    }

    async fn shutdown(&mut self) -> Result<(), LifecycleError> {
        Ok(())
    }
}

// B069 installs the proxy's spend callback; until then every event fails and counts as a handler exception.
pub struct PendingHandler;

#[async_trait]
impl SpendEventHandler for PendingHandler {
    async fn handle(&self, _line: Vec<u8>) -> Result<(), SpendEventError> {
        Err(SpendEventError::Failed {
            message: "the spend event handler is not installed yet (B069)".to_owned(),
        })
    }
}

#[must_use]
pub fn environment_log_level(environment: &BTreeMap<String, String>) -> Option<LevelFilter> {
    match parse_level(environment.get("LITELLM_LOG")?).ok()? {
        LogLevel::NotSet => None,
        LogLevel::Debug => Some(LevelFilter::DEBUG),
        LogLevel::Info => Some(LevelFilter::INFO),
        LogLevel::Warning => Some(LevelFilter::WARN),
        // tracing has no level above ERROR; CRITICAL keeps the error-level records only
        LogLevel::Error | LogLevel::Critical => Some(LevelFilter::ERROR),
    }
}

// the proxy component's subscriber with the LITELLM_LOG level applied; one global subscriber per process.
#[cfg_attr(test, mutants::skip)]
pub fn init_logging(level: Option<LevelFilter>) {
    tracing_subscriber::fmt()
        .json()
        .flatten_event(true)
        .with_target(false)
        .with_writer(io::stderr)
        .with_max_level(level.unwrap_or(LevelFilter::INFO))
        .init();
}

#[derive(Debug, Error)]
pub enum BootstrapError {
    #[error(transparent)]
    Settings(#[from] SettingsError),
    #[error(transparent)]
    Address(#[from] AddressError),
    #[error(transparent)]
    DatabaseSettings(#[from] DatabaseSettingsError),
    #[error(transparent)]
    DatabaseUrl(#[from] DatabaseUrlError),
    #[error(transparent)]
    Pool(#[from] PoolSettingsError),
}

#[derive(Debug)]
pub struct CollectorBootstrap {
    pub settings: CollectorSettings,
    pub address: CollectorAddress,
    pub drain_timeout: Duration,
    pub database: DatabaseUrlSettings,
    pub writer_url: Option<SecretString>,
    pub reader_url: Option<SecretString>,
    pub pool: PoolEnvironment,
}

impl CollectorBootstrap {
    pub fn load(
        environment: &BTreeMap<String, String>,
        address_override: Option<&str>,
    ) -> Result<Self, BootstrapError> {
        let mut settings = load_collector_settings(environment)?;
        if settings.job_role.is_none() {
            settings.job_role = Some(COLLECTOR_JOB_ROLE.to_owned());
        }
        let (drain_timeout, _) = settings.validate()?;
        let address = parse_collector_address(address_override.unwrap_or(&settings.address))?;
        let database = database_url_settings(environment)?;
        let auth = if database.iam_token_db_auth || database.azure_postgresql_auth {
            AuthMode::Token
        } else {
            AuthMode::Password
        };
        let writer_url = build_writer_url(&database, auth)?;
        let reader_url = build_reader_url(&database, auth)?.or_else(|| {
            database
                .database_url_read_replica
                .clone()
                .filter(|url| !url.expose_secret().is_empty())
        });
        let pool = pool_policy::from_env(environment)?;
        Ok(Self {
            settings,
            address,
            drain_timeout,
            database,
            writer_url,
            reader_url,
            pool,
        })
    }
}

pub async fn stop_signal() -> io::Result<()> {
    #[cfg(unix)]
    {
        let mut terminate = signal(SignalKind::terminate())?;
        let mut interrupt = signal(SignalKind::interrupt())?;
        let _signal = select(pin!(terminate.recv()), pin!(interrupt.recv())).await;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await
    }
}
