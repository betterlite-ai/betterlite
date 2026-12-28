use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, RwLock, Weak};

use betterlite_cache::backend::BackendError;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{BATCH_CACHE_SIZE_VARIABLE, DualCache, DualCacheSettings};
use betterlite_config::loader::{ConfigError, EnvironmentLookup};
use betterlite_config::sections::alert_settings::webhooks::resolve_alerting_webhooks;
use betterlite_logging::alert_batching::alert_delivery::{AlertDelivery, FlushTask};
use betterlite_logging::alert_digest::{DigestBuckets, DigestState};
use betterlite_logging::batch::logger::{
    BATCH_SIZE_VARIABLE, BatchQueue, BatchSettings, FLUSH_INTERVAL_VARIABLE,
};
use betterlite_logging::hanging_requests::cache::HangingCacheFactory;
use betterlite_logging::hanging_requests::check::{AlertingHangingRequestCheck, HangingCheckParts};
use betterlite_logging::hanging_requests::clock::Clock;
use betterlite_logging::hanging_requests::status::CompletionStatusCache;
use betterlite_logging::http_analytics_loggers::delivery::Delivery;
use betterlite_logging::latency_alerts::settings::{
    RequestAlertSettings, RequestAlertSettingsSource,
};
use betterlite_logging::latency_alerts::sink::AlertSink;
use betterlite_models::resolution::CatalogTables;
use indexmap::IndexMap;
use tokio_util::task::TaskTracker;

use super::clock::EpochDigestClock;
use super::delivery::{LiveAlertSettings, LiveCompletionStatus, RuntimeAlertSink};
use super::email::LegacyEmailPort;
use super::environment::SizedEnvironment;
use super::error::AlertRuntimeError;
use super::hanging::RuntimeHangingCacheFactory;
use super::options::RuntimeOptions;
use super::settings::RuntimeSettings;
use super::update::environment_frequency;
use betterlite_router_ports::completion_ports::api_base::RuntimeApiBase;

const CACHE_MAX_SIZE_PER_ITEM_KIB: i64 = 1024;
const SETTINGS_VARIABLES: [&str; 3] = [
    BATCH_SIZE_VARIABLE,
    FLUSH_INTERVAL_VARIABLE,
    BATCH_CACHE_SIZE_VARIABLE,
];

pub(crate) struct RuntimeInner<D> {
    pub(crate) settings: RwLock<RuntimeSettings>,
    pub(crate) environment: Arc<dyn EnvironmentLookup + Send + Sync>,
    pub(crate) environment_frequency: u32,
    pub(crate) cache: Arc<DualCache<LocalMemoryOps>>,
    pub(crate) delivery: Arc<AlertDelivery<D>>,
    pub(crate) hanging_check: Arc<AlertingHangingRequestCheck>,
    pub(crate) tasks: TaskTracker,
    pub(crate) email_port: Mutex<Option<Arc<dyn LegacyEmailPort>>>,
}

// SlackAlerting.__init__: no loop starts here, and B4027 builds its cache once from this threshold
pub(crate) fn assemble<D>(
    delivery: D,
    options: RuntimeOptions,
) -> Result<Arc<RuntimeInner<D>>, AlertRuntimeError<D::Error>>
where
    D: Delivery + 'static,
{
    let settings_map = settings_environment(options.environment.as_ref());
    let batch_settings = BatchSettings::from_environment(&settings_map)?;
    let cache = match &options.cache {
        Some(supplied) => Arc::clone(supplied),
        None => standalone_cache(Arc::clone(&options.clock), &settings_map)?,
    };
    let settings = settings_from(&options, options.environment.as_ref())?;
    let frequency = environment_frequency(options.environment.as_ref())?;
    let construction = RequestAlertSettings {
        alerting_configured: settings.alerting.is_some(),
        alert_types: settings.alert_types.clone(),
        alerting_threshold_seconds: settings.alerting_threshold_seconds,
    };
    let assembled_delivery = alert_delivery(
        &settings,
        batch_settings,
        delivery,
        &options.clock,
        &options.environment,
    );
    let environment = options.environment;
    let tasks = options.tasks;
    let clock = options.clock;
    let tables = CatalogTables::new(options.model_cost);
    Ok(Arc::new_cyclic(|runtime: &Weak<RuntimeInner<D>>| {
        let check = hanging_check(runtime, construction, &cache, Arc::clone(&clock), tables);
        RuntimeInner {
            settings: RwLock::new(settings),
            environment,
            environment_frequency: frequency,
            cache,
            delivery: Arc::new(assembled_delivery),
            hanging_check: check,
            tasks,
            email_port: Mutex::new(None),
        }
    }))
}

fn settings_from(
    options: &RuntimeOptions,
    environment: &(dyn EnvironmentLookup + Send + Sync),
) -> Result<RuntimeSettings, ConfigError> {
    let lookup = SizedEnvironment { environment };
    let alert_to_webhook_url = match &options.alert_to_webhook_url {
        Some(raw) => Some(resolve_alerting_webhooks(raw.clone(), &lookup)?),
        None => None,
    };
    Ok(RuntimeSettings {
        alerting: options.alerting.clone(),
        alerting_threshold_seconds: options.alerting_threshold_seconds,
        alert_types: options.alert_types.clone(),
        alerting_args: options.alerting_args.clone(),
        alert_type_config: options.alert_type_config.clone(),
        alert_to_webhook_url,
        default_webhook_url: options.default_webhook_url.clone(),
        router: options.router.clone(),
    })
}

fn alert_delivery<D>(
    settings: &RuntimeSettings,
    batch_settings: BatchSettings,
    delivery: D,
    clock: &Clock,
    environment: &Arc<dyn EnvironmentLookup + Send + Sync>,
) -> AlertDelivery<D> {
    AlertDelivery {
        queue: BatchQueue::new(batch_settings),
        digests: DigestBuckets {
            state: Mutex::new(DigestState {
                config: settings.alert_type_config.clone(),
                entries: IndexMap::new(),
            }),
            clock: Arc::new(EpochDigestClock {
                epoch: Arc::clone(clock),
            }),
        },
        delivery,
        log_to_console: settings.alerting_args.log_to_console,
        environment: Arc::clone(environment),
        flush_task: FlushTask::default(),
    }
}

fn hanging_check<D>(
    runtime: &Weak<RuntimeInner<D>>,
    construction: RequestAlertSettings,
    cache: &Arc<DualCache<LocalMemoryOps>>,
    clock: Clock,
    tables: CatalogTables,
) -> Arc<AlertingHangingRequestCheck>
where
    D: Delivery + 'static,
{
    let sink: Arc<dyn AlertSink> = Arc::new(RuntimeAlertSink {
        runtime: Weak::clone(runtime),
    });
    let settings: Arc<dyn RequestAlertSettingsSource> = Arc::new(LiveAlertSettings {
        runtime: Weak::clone(runtime),
        construction,
    });
    let completed: Arc<dyn CompletionStatusCache> = Arc::new(LiveCompletionStatus {
        cache: Arc::clone(cache),
    });
    let caches: Arc<dyn HangingCacheFactory> = Arc::new(RuntimeHangingCacheFactory {
        clock: Arc::clone(&clock),
    });
    Arc::new(AlertingHangingRequestCheck::new(HangingCheckParts {
        sink,
        api_base: Arc::new(RuntimeApiBase { tables }),
        settings,
        completed,
        caches,
        clock,
    }))
}

fn settings_environment(
    environment: &(dyn EnvironmentLookup + Send + Sync),
) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for name in SETTINGS_VARIABLES {
        if let Some(value) = environment.lookup(name) {
            map.insert(name.to_owned(), value);
        }
    }
    map
}

fn standalone_cache(
    clock: Clock,
    settings_map: &BTreeMap<String, String>,
) -> Result<Arc<DualCache<LocalMemoryOps>>, BackendError> {
    let operations = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, clock)?;
    let settings = DualCacheSettings::from_environment(settings_map);
    Ok(Arc::new(DualCache::new(
        Arc::new(operations),
        None,
        settings,
    )))
}
