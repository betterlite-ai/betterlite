use std::io;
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
use betterlite_server::spend::runtime::SpendRuntimeSlot;
use jiff::tz::TimeZoneDatabase;
use rand::rngs::SysError;
use secrecy::SecretString;
use thiserror::Error;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing_subscriber::{Registry, filter::Targets, reload};

use crate::background_jobs::BackgroundJobInputs;
use crate::lifespan::error::StepError;

use self::router::SharedModelListCache;

mod budget;
mod health;
mod model_cost;
mod redis;
mod roi;
mod router;
pub mod shutdown;
mod shutdown_ports;
mod startup;
mod startup_helpers;
pub(crate) mod tests;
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
pub struct PromptDetectors {
    pub entries: Vec<PromptInjectionDetection>,
    pub ready: bool,
}
impl PromptDetectors {
    fn edit(snapshot: &mut Arc<Self>) -> Result<&mut Self, StepError> {
        let detectors = Arc::get_mut(snapshot).ok_or_else(|| {
            StepError::new("prompt_injection", io::Error::other("detectors are in use"))
        })?;
        detectors.ready = false;
        Ok(detectors)
    }
}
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
struct InstalledResources {
    cache_targets: Option<Arc<CacheAttachTargets>>,
    cache_usage: Option<Arc<RedisCache>>,
    background_jobs: Option<BackgroundJobInputs>,
    router: Arc<RouterHandle>,
    credentials: CredentialSource,
    health_results: Arc<HealthResultsCache>,
    deployment_source: Option<Arc<dyn DeploymentSource>>,
    model_list_cache: Arc<dyn ModelListCache>,
    http_client: Option<Arc<ProxiedClient>>,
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
    resources: Mutex<InstalledResources>,
    detectors: RwLock<Arc<PromptDetectors>>,
    zones: Mutex<TimeZoneDatabase>,
    live: Mutex<SettingsStore>,
    spend_runtime: SpendRuntimeSlot,
}
impl ProductionStartup {
    #[must_use]
    pub fn new(reload: reload::Handle<Targets, Registry>) -> Self {
        let resources = InstalledResources {
            cache_targets: None,
            cache_usage: None,
            background_jobs: None,
            router: Arc::new(RouterHandle::default()),
            credentials: Arc::new(CredentialSnapshot::default),
            health_results: Arc::new(HealthResultsCache::default()),
            deployment_source: None,
            model_list_cache: Arc::new(SharedModelListCache::default()),
            http_client: None,
        };
        Self {
            reload,
            runtime: Mutex::new(RuntimeHandles::default()),
            master_key: Mutex::new(None),
            resources: Mutex::new(resources),
            detectors: RwLock::default(),
            zones: Mutex::new(TimeZoneDatabase::bundled()),
            live: Mutex::new(SettingsStore::from(Section::GeneralSettings)),
            spend_runtime: SpendRuntimeSlot::default(),
        }
    }
    // the slot production_parts also hands to stop's spend ports, so stop drains the runtime start installs
    #[must_use]
    pub fn with_spend_runtime(mut self, slot: SpendRuntimeSlot) -> Self {
        self.spend_runtime = slot;
        self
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
        if let Some(router) = incoming.router {
            held.router = router;
        }
        if let Some(credentials) = incoming.credentials {
            held.credentials = credentials;
        }
        if let Some(results) = incoming.health_results {
            held.health_results = results;
        }
        if let Some(cache) = incoming.model_list_cache {
            held.model_list_cache = cache;
        }
        held.deployment_source = incoming
            .deployment_source
            .or_else(|| held.deployment_source.take());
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
    pub async fn register_prompt_detector(
        &self,
        detector: PromptInjectionDetection,
    ) -> Result<(), StepError> {
        let mut held = self.detectors.write().await;
        PromptDetectors::edit(&mut held)?.entries.push(detector);
        drop(held);
        Ok(())
    }
    pub async fn prompt_detectors(&self) -> Arc<PromptDetectors> {
        let held = self.detectors.read().await;
        if held.ready {
            Arc::clone(&held)
        } else {
            Arc::default()
        }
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
