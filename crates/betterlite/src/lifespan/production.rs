use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_config::sections::settings::{JsonValue, Section, SettingsStore};
use betterlite_config::types::Config;
use betterlite_guardrails::prompt_injection::hook::PromptInjectionDetection;
use betterlite_openai::compatible_models::ModelListCache;
use betterlite_redis::redis_cache::RedisCache;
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

use self::router::SharedModelListCache;

mod budget;
mod health;
mod redis;
mod router;
mod serve;
pub mod shutdown;
mod shutdown_ports;
mod startup;
mod startup_helpers;
mod tests;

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

pub type CredentialSource = Arc<dyn Fn() -> CredentialSnapshot + Send + Sync>;

#[derive(Default)]
struct RuntimeHandles {
    tasks: TaskTracker,
    health_cancel: CancellationToken,
}

pub struct ProductionStartup {
    reload: reload::Handle<Targets, Registry>,
    runtime: Mutex<RuntimeHandles>,
    master_key: Mutex<Option<SecretString>>,
    jobs: Mutex<Option<BackgroundJobInputs>>,
    targets: Mutex<Option<Arc<CacheAttachTargets>>>,
    usage: Mutex<Option<Arc<RedisCache>>>,
    router: Mutex<Arc<RouterHandle>>,
    pub detectors: Arc<Mutex<Vec<PromptInjectionDetection>>>,
    zones: Mutex<TimeZoneDatabase>,
    sources: Mutex<Option<Arc<dyn DeploymentSource>>>,
    health: Mutex<Arc<HealthResultsCache>>,
    creds: Mutex<CredentialSource>,
    models: Mutex<Arc<dyn ModelListCache>>,
    live: Mutex<SettingsStore>,
}

impl ProductionStartup {
    #[must_use]
    pub fn new(reload: reload::Handle<Targets, Registry>) -> Self {
        Self {
            reload,
            runtime: Mutex::new(RuntimeHandles::default()),
            master_key: Mutex::new(None),
            jobs: Mutex::new(None),
            targets: Mutex::new(None),
            usage: Mutex::new(None),
            router: Mutex::new(Arc::new(RouterHandle::default())),
            detectors: Arc::new(Mutex::new(Vec::new())),
            zones: Mutex::new(TimeZoneDatabase::bundled()),
            sources: Mutex::new(None),
            health: Mutex::new(Arc::new(HealthResultsCache::default())),
            creds: Mutex::new(Arc::new(CredentialSnapshot::default)),
            models: Mutex::new(Arc::new(SharedModelListCache::default())),
            live: Mutex::new(SettingsStore::from(Section::GeneralSettings)),
        }
    }

    pub fn supply_background_job_inputs(&self, inputs: BackgroundJobInputs) {
        let mut held = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
        *held = Some(inputs);
    }

    pub fn install_deployment_source(&self, source: Arc<dyn DeploymentSource>) {
        let mut held = self.sources.lock().unwrap_or_else(PoisonError::into_inner);
        *held = Some(source);
    }

    pub fn install_cache_targets(&self, targets: Arc<CacheAttachTargets>) {
        let mut held = self.targets.lock().unwrap_or_else(PoisonError::into_inner);
        *held = Some(targets);
    }

    pub fn install_cache_usage(&self, redis: Arc<RedisCache>) {
        let mut held = self.usage.lock().unwrap_or_else(PoisonError::into_inner);
        *held = Some(redis);
    }

    pub fn install_router(&self, router: Arc<RouterHandle>) {
        let mut held = self.router.lock().unwrap_or_else(PoisonError::into_inner);
        *held = router;
    }

    pub fn install_credential_source(&self, source: CredentialSource) {
        let mut held = self.creds.lock().unwrap_or_else(PoisonError::into_inner);
        *held = source;
    }

    pub fn install_model_list_cache(&self, cache: Arc<dyn ModelListCache>) {
        let mut held = self.models.lock().unwrap_or_else(PoisonError::into_inner);
        *held = cache;
    }

    pub fn install_health_results(&self, results: Arc<HealthResultsCache>) {
        let mut held = self.health.lock().unwrap_or_else(PoisonError::into_inner);
        *held = results;
    }

    pub(super) fn retain_live_settings(&self, settings: SettingsStore) -> SettingsStore {
        let mut held = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        *held = settings.clone();
        settings
    }

    #[must_use]
    pub fn live_general_settings(&self) -> SettingsStore {
        self.live
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn register_prompt_detector(&self, detector: PromptInjectionDetection) {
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
