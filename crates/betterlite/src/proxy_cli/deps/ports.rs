use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use betterlite_config::sections::database_startup::startup::StartupSettings;
use betterlite_db::database_tokens::settings::TokenToggles;
use betterlite_server::server::listener::ListenerOptions;
use betterlite_server_ops::database_startup::serving::StartupDatabase;
use betterlite_server_ops::worker_options::LaunchPlan;

use crate::job_scheduler::BoxFuture;
use crate::lifespan::error::LifespanError;
use crate::lifespan::{LifespanInputs, run_proxy};

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct PortError {
    pub message: String,
}

// The xAI OAuth login B1401 builds; production has no browser or credential assembly yet
pub trait XaiLogin: Send + Sync {
    fn login(&self) -> BoxFuture<'_, Result<(PathBuf, Option<i64>), PortError>>;
}

// USE_AWS_KMS decrypts the process environment through B4412's decrypt_env_var
pub trait KmsDecryptor: Send + Sync {
    fn decrypt<'environment>(
        &'environment self,
        environment: &'environment BTreeMap<String, String>,
    ) -> BoxFuture<'environment, Result<BTreeMap<String, String>, PortError>>;
}

// B712's DatabaseURLSettings::apply_writer_url_to_env, including its token strategies
pub trait TokenAuthApplier: Send + Sync {
    fn apply(
        &self,
        environment: &mut BTreeMap<String, String>,
        toggles: TokenToggles,
    ) -> Result<(), PortError>;
}

// B4177's metrics server process
pub trait MetricsProcess: Send + Sync {
    fn spawn(&self, host: &str, port: u16, directory: &Path) -> Result<u32, io::Error>;
}

// B4177's launchers for --run_gunicorn, --run_hypercorn and --run_granian, with the listener settings B121 derives for each
pub trait BackendLauncher: Send + Sync {
    fn launch(
        &self,
        plan: LaunchPlan,
        listener: ListenerOptions,
    ) -> BoxFuture<'_, Result<(), PortError>>;
}

// The proxy's startup, serve and shutdown order: B8374's run_proxy unless the caller injects it
pub trait LifespanRunner: Send + Sync {
    fn run(&self, inputs: LifespanInputs) -> BoxFuture<'_, Result<(), LifespanError>>;
}

pub struct RealLifespanRunner;

impl LifespanRunner for RealLifespanRunner {
    fn run(&self, inputs: LifespanInputs) -> BoxFuture<'_, Result<(), LifespanError>> {
        Box::pin(run_proxy(inputs))
    }
}

// B051's migration work behind run_server's database block
pub trait DatabaseStartupFactory: Send + Sync {
    fn build(&self, settings: StartupSettings) -> Result<Arc<dyn StartupDatabase>, PortError>;
}
