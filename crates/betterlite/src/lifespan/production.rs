use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_config::sections::settings::{JsonValue, Section, SettingsStore};
use betterlite_config::types::Config;
use betterlite_guardrails::prompt_injection::hook::PromptInjectionDetection;
use betterlite_http::proxy::ProxiedClient;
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
use tokio::sync::RwLock;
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

pub type SharedPromptDetectors = Arc<RwLock<Vec<PromptInjectionDetection>>>;
#[derive(Default)]
pub struct StartupResources {
    pub cache_targets: Option<Arc<CacheAttachTargets>>,
    pub cache_usage: Option<Arc<RedisCache>>,
    pub background_jobs: Option<BackgroundJobInputs>,
    pub router: Option<Arc<RouterHandle>>,
    pub credentials: Option<CredentialSource>,
    pub health_results: Option<Arc<HealthResultsCache>>,
    pub deployment_source: Option<Arc<dyn DeploymentSource>>,
    pub model_list_cache: Option<Arc<dyn ModelListCache>>,
    pub http_client: Option<Arc<ProxiedClient>>,
}
#[derive(Default)]
struct RuntimeHandles {
    tasks: TaskTracker,
    health_cancel: CancellationToken,
}
pub struct ProductionStartup {
    reload: reload::Handle<Targets, Registry>,
    runtime: Mutex<RuntimeHandles>,
    master_key: Mutex<Option<SecretString>>,
    resources: Mutex<StartupResources>,
    detectors: SharedPromptDetectors,
    zones: Mutex<TimeZoneDatabase>,
    live: Mutex<SettingsStore>,
}
impl ProductionStartup {
    #[must_use]
    pub fn new(reload: reload::Handle<Targets, Registry>) -> Self {
        let resources = StartupResources {
            cache_targets: None,
            cache_usage: None,
            background_jobs: None,
            router: Some(Arc::new(RouterHandle::default())),
            credentials: Some(Arc::new(CredentialSnapshot::default)),
            health_results: Some(Arc::new(HealthResultsCache::default())),
            deployment_source: None,
            model_list_cache: Some(Arc::new(SharedModelListCache::default())),
            http_client: None,
        };
        Self {
            reload,
            runtime: Mutex::new(RuntimeHandles::default()),
            master_key: Mutex::new(None),
            resources: Mutex::new(resources),
            detectors: Arc::new(RwLock::new(Vec::new())),
            zones: Mutex::new(TimeZoneDatabase::bundled()),
            live: Mutex::new(SettingsStore::from(Section::GeneralSettings)),
        }
    }
    pub fn install_resources(&self, incoming: StartupResources) {
        let mut held = self
            .resources
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        held.cache_targets = incoming.cache_targets.or_else(|| held.cache_targets.take());
        held.cache_usage = incoming.cache_usage.or_else(|| held.cache_usage.take());
        held.background_jobs = incoming
            .background_jobs
            .or_else(|| held.background_jobs.take());
        held.router = incoming.router.or_else(|| held.router.take());
        held.credentials = incoming.credentials.or_else(|| held.credentials.take());
        held.health_results = incoming
            .health_results
            .or_else(|| held.health_results.take());
        held.deployment_source = incoming
            .deployment_source
            .or_else(|| held.deployment_source.take());
        held.model_list_cache = incoming
            .model_list_cache
            .or_else(|| held.model_list_cache.take());
        held.http_client = incoming.http_client.or_else(|| held.http_client.take());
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
    pub async fn register_prompt_detector(&self, detector: PromptInjectionDetection) {
        let mut detectors = self.detectors.write().await;
        let count = detectors.len().saturating_add(1);
        detectors.push(detector);
        drop(detectors);
        tracing::debug!(detectors = count, "registered a prompt injection detector");
    }
    #[must_use]
    pub fn prompt_detectors(&self) -> SharedPromptDetectors {
        tracing::debug!("sharing the prompt injection detectors");
        Arc::clone(&self.detectors)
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
