use std::error::Error;
use std::io;

use betterlite_auth::master_key_boot::enforce::BootError;
use betterlite_config::sections::includes::LoadError;
use betterlite_logging::metrics_cleanup::CleanupError;

use super::StartupHookError;
use super::config_source::ConfigSourceError;
use super::ports::ServeError;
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
    ConfigLoad(#[from] super::config_load::error::ConfigLoadError),
    #[error(transparent)]
    SyncWiring(#[from] super::sync_wiring::error::SyncWiringError),
    #[error(transparent)]
    RouterBoot(#[from] super::router_boot::RouterBootError),
    #[error(transparent)]
    CloudRedisAuth(
        #[from] betterlite_server_ops::redis_cloud_auth::production::CloudRedisAuthSetupError,
    ),
    #[error("the Prometheus multiprocess writer could not be built: {source}")]
    Multiprocess {
        #[source]
        source: betterlite_prometheus::multiprocess::MultiprocessError,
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
