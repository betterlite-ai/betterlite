use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_guardrails::prompt_injection::hook::PromptInjectionDetection;
use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use betterlite_server::health_shared::background::DeploymentSource;
use betterlite_server::health_shared::results::HealthResultsCache;
use betterlite_server::proxy_router::handle::RouterHandle;
use betterlite_server::shared_ports::cache::CacheAttachTargets;
use jiff::tz::TimeZoneDatabase;
use rand::rngs::SysError;
use secrecy::SecretString;
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing_subscriber::{Registry, filter::Targets, reload};

use crate::background_jobs::BackgroundJobInputs;

mod budget;
mod health;
mod redis;
mod router;
mod serve;
mod shutdown;
mod shutdown_ports;
mod startup;
mod startup_helpers;
mod tests;

pub use self::serve::{ProxyServe, RealProxyServe, ServeAddress};
pub use shutdown::ProductionShutdown;

const IN_MEMORY_CACHE_KIB: i64 = 1024_i64;
const VERBOSE_TARGETS: [&str; 3] = ["LiteLLM", "LiteLLM Router", "LiteLLM Proxy"];
const LANGFUSE_FLUSH_MS: u64 = 10_000_u64;
const GLOBAL_SPEND_DEADLINE_SECONDS: f64 = 5.0_f64;
const TEAM_BUDGET_DEADLINE_SECONDS: f64 = 5.0_f64;
const HEALTH_SAVE_DEADLINE_SECONDS: f64 = 5.0_f64;
const RNG_SEED_ERROR: &str = "the background job scheduler could not be seeded from the OS";

#[derive(Debug, Error)]
#[error("{RNG_SEED_ERROR}")]
pub(super) struct RngSeedFailure {
    #[source]
    pub(super) source: SysError,
}

#[derive(Debug, Error)]
#[error("the timezone directory {directory} could not be loaded")]
pub(super) struct TimezoneFailure {
    pub(super) directory: String,
    #[source]
    pub(super) source: jiff::Error,
}

struct RuntimeHandles {
    tasks: TaskTracker,
    health_cancel: CancellationToken,
}

impl Default for RuntimeHandles {
    fn default() -> Self {
        Self {
            tasks: TaskTracker::new(),
            health_cancel: CancellationToken::new(),
        }
    }
}

pub struct ProductionStartup {
    reload: reload::Handle<Targets, Registry>,
    runtime: Mutex<RuntimeHandles>,
    master_key: Mutex<Option<SecretString>>,
    background_inputs: Mutex<Option<BackgroundJobInputs>>,
    targets: Mutex<Option<Arc<CacheAttachTargets>>>,
    router: Mutex<Arc<RouterHandle>>,
    detectors: Arc<Mutex<Vec<PromptInjectionDetection>>>,
    zones: Mutex<TimeZoneDatabase>,
    deployments: Mutex<Option<Arc<dyn DeploymentSource>>>,
    health_results: Arc<HealthResultsCache>,
}

impl ProductionStartup {
    #[must_use]
    pub fn new(reload: reload::Handle<Targets, Registry>) -> Self {
        Self {
            reload,
            runtime: Mutex::new(RuntimeHandles::default()),
            master_key: Mutex::new(None),
            background_inputs: Mutex::new(None),
            targets: Mutex::new(None),
            router: Mutex::new(Arc::new(RouterHandle::default())),
            detectors: Arc::new(Mutex::new(Vec::new())),
            zones: Mutex::new(TimeZoneDatabase::bundled()),
            deployments: Mutex::new(None),
            health_results: Arc::new(HealthResultsCache::default()),
        }
    }

    pub fn supply_background_job_inputs(&self, inputs: BackgroundJobInputs) {
        *self
            .background_inputs
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(inputs);
    }

    pub fn install_cache_targets(&self, targets: Arc<CacheAttachTargets>) {
        *self.targets.lock().unwrap_or_else(PoisonError::into_inner) = Some(targets);
    }

    pub fn install_deployment_source(&self, source: Arc<dyn DeploymentSource>) {
        *self
            .deployments
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(source);
    }

    pub fn register_prompt_injection_detector(&self, detector: PromptInjectionDetection) {
        self.detectors
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(detector);
    }

    #[must_use]
    pub fn tasks(&self) -> TaskTracker {
        self.runtime
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .tasks
            .clone()
    }

    #[must_use]
    pub fn health_cancel(&self) -> CancellationToken {
        self.runtime
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .health_cancel
            .clone()
    }

    #[must_use]
    pub fn zone_database(&self) -> TimeZoneDatabase {
        self.zones
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    #[must_use]
    pub fn router_handle(&self) -> Arc<RouterHandle> {
        Arc::clone(&self.router.lock().unwrap_or_else(PoisonError::into_inner))
    }

    #[must_use]
    pub fn prompt_injection_detectors(&self) -> Arc<Mutex<Vec<PromptInjectionDetection>>> {
        Arc::clone(&self.detectors)
    }

    #[must_use]
    pub fn health_results(&self) -> Arc<HealthResultsCache> {
        Arc::clone(&self.health_results)
    }

    pub(crate) fn cached_master_key(&self, config: &Config) -> Option<SecretString> {
        let cached = self
            .master_key
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        cached.or_else(|| config.general_settings.master_key.clone())
    }
}

pub(super) fn config_json(fields: &ConfigObject) -> JsonValue {
    JsonValue::Object(
        fields
            .iter()
            .map(|(key, value)| (key.clone(), config_json_value(value)))
            .collect(),
    )
}

fn config_json_value(value: &ConfigValue) -> JsonValue {
    match value {
        ConfigValue::Null => JsonValue::Null,
        ConfigValue::Bool(flag) => JsonValue::Bool(*flag),
        ConfigValue::Number(number) => JsonValue::Number(number.clone()),
        ConfigValue::Text(text) => JsonValue::String(text.clone()),
        ConfigValue::List(items) => JsonValue::Array(items.iter().map(config_json_value).collect()),
        ConfigValue::Object(fields) => config_json(fields),
    }
}
