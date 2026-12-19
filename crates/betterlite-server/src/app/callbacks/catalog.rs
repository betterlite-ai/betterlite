pub mod generic_api;
pub mod prometheus;
pub mod prompt_factory;
pub mod team;
mod tests;

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_config::sections::callback_settings::generic_api::GenericApiEntry;
use betterlite_config::types::Config;
use betterlite_logging::batch::logger::BatchSettings;
use betterlite_logging::datadog_logging::logger::DatadogLogger;
use betterlite_logging::datadog_logging::transport::{PooledTransport, Transport};
use betterlite_logging::dynamic_logger_cache::DynamicLoggerCache;
use betterlite_logging::generic_api_logger::compat_callbacks::{
    CompatibleCallbacks, is_callback_compatible,
};
use betterlite_logging::generic_api_logger::generic_logger::GenericApiLogger;
use betterlite_logging::generic_api_logger::generic_logger::retry::{RetrySleeper, SystemSleeper};
use betterlite_logging::generic_api_logger::generic_logger::transport::{
    PooledPostTransport, PostTransport,
};
use betterlite_logging::http_analytics_loggers::delivery::DELIVERY_DEADLINE;
use betterlite_logging::newrelic_metrics::logger::NewRelicMetricsLogger;
use betterlite_logging::newrelic_metrics::transport::{NewRelicTransport, PooledNewRelicTransport};
use betterlite_prompts::litellm_agent_resolver::LitellmAgentResolver;
use betterlite_server_ops::prometheus_hooks::hooks::PrometheusHooks;
use tokio::runtime::Handle;
use tokio_util::task::TaskTracker;

use self::generic_api::{GenericLookup, GenericSlot};
use self::prometheus::lookups::SharedBudgetLookups;
use self::prometheus::router::LiveRouterPorts;
use self::prometheus::{PrometheusConfig, PrometheusPorts};
use crate::health_readiness::shutdown_state::ShutdownState;
use crate::state::shared::Shared;

pub type CacheClock = Arc<dyn Fn() -> f64 + Send + Sync>;

const INIT_ERROR: &str = "[Non-Blocking Error] Error initializing custom logger";

// one variant per logger type a configured callback name resolves to here
#[derive(Clone)]
pub enum ResolvedLogger {
    Prometheus(Arc<PrometheusHooks>),
    Datadog(Arc<DatadogLogger>),
    NewRelicMetrics(Arc<NewRelicMetricsLogger>),
    LitellmAgent(Arc<LitellmAgentResolver>),
    GenericApi(Arc<GenericApiLogger>),
}

// the outside world every logger built here talks to; new takes it from Shared, the tests from fakes
pub struct CatalogPorts {
    pub environment: Arc<BTreeMap<String, String>>,
    pub tasks: TaskTracker,
    pub shutdown: Arc<ShutdownState>,
    pub generic_api: Arc<dyn PostTransport>,
    pub datadog: Arc<dyn Transport>,
    pub newrelic: Arc<dyn NewRelicTransport>,
    pub sleeper: Arc<dyn RetrySleeper>,
    pub clock: CacheClock,
    pub prometheus: PrometheusPorts,
}

// LiteLLM's _in_memory_loggers for these names, the two dynamic logger caches and _generic_api_logger_cache
pub struct CallbackLoggers {
    ports: CatalogPorts,
    batch: BatchSettings,
    prometheus: PrometheusConfig,
    generic_entries: BTreeMap<String, GenericApiEntry>,
    compatible: CompatibleCallbacks,
    datadog: Mutex<Option<Arc<DatadogLogger>>>,
    datadog_cache: DynamicLoggerCache<Arc<DatadogLogger>>,
    newrelic_cache: DynamicLoggerCache<Arc<NewRelicMetricsLogger>>,
    agent: Mutex<Option<Arc<LitellmAgentResolver>>>,
    generic: Mutex<BTreeMap<String, GenericSlot>>,
}

impl CallbackLoggers {
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        let ports = CatalogPorts {
            environment: Arc::new(shared.environment.clone()),
            tasks: shared.http.tracker.clone(),
            shutdown: Arc::clone(&shared.shutdown),
            generic_api: Arc::new(PooledPostTransport {
                client: shared.http.clone(),
            }),
            datadog: Arc::new(PooledTransport {
                client: shared.http.clone(),
            }),
            newrelic: Arc::new(PooledNewRelicTransport {
                client: shared.http.clone(),
                deadline: DELIVERY_DEADLINE,
            }),
            sleeper: Arc::new(SystemSleeper),
            clock: Arc::new(|| {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0.0_f64, |elapsed| elapsed.as_secs_f64())
            }),
            prometheus: PrometheusPorts {
                registry: Arc::clone(&shared.prometheus_registry),
                router: Arc::new(LiveRouterPorts {
                    views: Arc::clone(&shared.router_views),
                    counters: Arc::clone(&shared.cache),
                }),
                budget: Arc::new(SharedBudgetLookups::new(config, shared)),
            },
        };
        Self::with_ports(config, ports)
    }

    #[must_use]
    pub fn with_ports(config: &Config, ports: CatalogPorts) -> Self {
        let batch = BatchSettings::from_environment(&ports.environment).unwrap_or_else(|error| {
            tracing::warn!(%error, "the batch settings fall back to their defaults");
            BatchSettings::default()
        });
        let compatible = CompatibleCallbacks::embedded().unwrap_or_else(|error| {
            tracing::error!(%error, "the generic_api compatible callbacks are unavailable");
            CompatibleCallbacks::default()
        });
        let generic_entries = config
            .sections
            .callback_settings
            .callback_settings
            .iter()
            .filter_map(|(name, entry)| Some((name.clone(), entry.generic_api.clone()?)))
            .collect();
        let (datadog_cache, newrelic_cache) = team::team_caches(&ports);
        Self {
            batch,
            prometheus: PrometheusConfig::new(config),
            generic_entries,
            compatible,
            datadog: Mutex::new(None),
            datadog_cache,
            newrelic_cache,
            agent: Mutex::new(None),
            generic: Mutex::new(BTreeMap::new()),
            ports,
        }
    }

    // _safe_add_callback_to_list tries generic_api first, then _init_custom_logger_compatible_class runs its arms
    #[must_use]
    pub fn resolve(&self, name: &str, params: &BTreeMap<String, String>) -> Option<ResolvedLogger> {
        let lookup = match self.generic_entries.get(name) {
            Some(entry) => generic_api::configured(self, name, entry),
            None if is_callback_compatible(&self.compatible, name) => {
                GenericLookup::Handled(generic_api::named(self, name, Some(name)))
            }
            None => GenericLookup::NotGeneric,
        };
        if let GenericLookup::Handled(logger) = lookup {
            return logger.map(ResolvedLogger::GenericApi);
        }
        match name {
            "prometheus" => prometheus::hooks(self).map(ResolvedLogger::Prometheus),
            "datadog" => team::datadog(self, params).map(ResolvedLogger::Datadog),
            "newrelic" => team::newrelic(self, params).map(ResolvedLogger::NewRelicMetrics),
            "litellm_agent" => {
                let mut installed = self.agent.lock().unwrap_or_else(PoisonError::into_inner);
                let resolver = installed.get_or_insert_with(|| Arc::new(LitellmAgentResolver));
                Some(ResolvedLogger::LitellmAgent(Arc::clone(resolver)))
            }
            "generic_api" => generic_api::named(self, name, None).map(ResolvedLogger::GenericApi),
            _ => None,
        }
    }
}

// a logger's background work joins the server tracker; with no runtime to run it there is nothing to start
fn spawn_tracked<Task>(tasks: &TaskTracker, task: Task)
where
    Task: Future<Output = ()> + Send + 'static,
{
    match Handle::try_current() {
        Ok(handle) => {
            let _task = tasks.spawn_on(task, &handle);
        }
        Err(error) => tracing::debug!(%error, "the logger task did not start"),
    }
}
