use std::error::Error;
use std::io;

use betterlite_auth::master_key_boot::enforce::BootError;
use betterlite_config::sections::includes::LoadError;
use betterlite_logging::metrics_cleanup::CleanupError;
use betterlite_prometheus::multiprocess::MultiprocessError;
use betterlite_redact::error::RedactionError;
use betterlite_server_ops::redis_cloud_auth::production::CloudRedisAuthSetupError;

use super::StartupHookError;
use super::config_load::error::ConfigLoadError;
use super::config_source::ConfigSourceError;
use super::guardrail_boot::GuardrailBootError;
use super::guardrail_classes::error::ClassPortsError;
use super::ports::ServeError;
use super::router_boot::RouterBootError;
use super::sync_wiring::error::SyncWiringError;
use crate::banner::BannerError;
use crate::startup_checks::error::StartupCheckError;

#[derive(Debug, thiserror::Error)]
pub enum LifespanError {
    #[error(transparent)]
    Banner(#[from] BannerError),
    #[error(transparent)]
    ConfigSource(#[from] ConfigSourceError),
    #[error("the config file {path} could not be loaded: {source}")]
    ConfigFile {
        path: String,
        #[source]
        source: Box<LoadError>,
    },
    #[error("writing startup output failed: {source}")]
    Output {
        #[source]
        source: io::Error,
    },
    #[error(transparent)]
    Environment(#[from] betterlite_env::EnvError),
    #[error(transparent)]
    MasterKey(#[from] BootError),
    #[error(transparent)]
    Step(#[from] StepError),
    #[error(transparent)]
    StartupHook(#[from] StartupHookError),
    #[error(
        "LITELLM_WORKER_STARTUP_HOOKS names a hook but no Python host is installed for startup hooks"
    )]
    StartupHooksNeedPython,
    #[error("the Prometheus multiprocess directory could not be cleaned: {source}")]
    PrometheusCleanup {
        #[source]
        source: CleanupError,
    },
    #[error(transparent)]
    StartupCheck(#[from] StartupCheckError),
    #[error("the auth cache memory tier could not be built")]
    AuthCache,
    #[error("{feature} is configured but no implementation is installed for it")]
    NotBuilt { feature: &'static str },
    #[error(transparent)]
    ConfigLoad(#[from] ConfigLoadError),
    #[error(transparent)]
    SyncWiring(#[from] SyncWiringError),
    #[error(transparent)]
    RouterBoot(#[from] RouterBootError),
    #[error(transparent)]
    GuardrailClasses(#[from] ClassPortsError),
    #[error(transparent)]
    GuardrailBoot(#[from] GuardrailBootError),
    #[error(transparent)]
    CloudRedisAuth(#[from] CloudRedisAuthSetupError),
    #[error("the Prometheus multiprocess writer could not be built: {source}")]
    Multiprocess {
        #[source]
        source: MultiprocessError,
    },
    #[error("the tool call store could not be built: {source}")]
    ToolCalls {
        #[source]
        source: RedactionError,
    },
    #[error(transparent)]
    Serve(#[from] ServeError),
}

#[derive(Debug, thiserror::Error)]
#[error("{step} failed: {source}")]
pub struct StepError {
    pub step: &'static str,
    #[source]
    pub source: Box<dyn Error + Send + Sync>,
}

impl StepError {
    #[must_use]
    pub fn new<S>(step: &'static str, source: S) -> Self
    where
        S: Error + Send + Sync + 'static,
    {
        Self {
            step,
            source: Box::new(source),
        }
    }
}
