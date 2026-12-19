use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use betterlite_logging::datadog_logging::batch;
use betterlite_logging::datadog_logging::clock::SystemClock;
use betterlite_logging::datadog_logging::logger::{DatadogDeps, DatadogLogger, uuid_id};
use betterlite_logging::datadog_logging::settings::{DatadogInit, DatadogInitParams};
use betterlite_logging::datadog_team_handler::{
    DatadogTeamSettings, get_datadog_logger_for_request,
};
use betterlite_logging::dynamic_logger_cache::{DynamicLoggerCache, RemovalEffect};
use betterlite_logging::newrelic_metrics::clock::system_clock;
use betterlite_logging::newrelic_metrics::logger::{NewRelicDeps, NewRelicMetricsLogger};
use betterlite_logging::newrelic_team_handler::newrelic_logger_for_request;

use super::{CallbackLoggers, CatalogPorts, spawn_tracked};

// the arm tests these three with Python truthiness, so an empty value counts as absent
const DATADOG_TEAM_KEYS: [&str; 3] = ["dd_api_key", "dd_site", "dd_agent_host"];
const NEWRELIC_TEAM_KEY: &str = "newrelic_api_key";
const INIT_ERROR: &str = "[Non-Blocking Error] Error initializing custom logger";

pub(super) fn datadog_cache(ports: &CatalogPorts) -> DynamicLoggerCache<Arc<DatadogLogger>> {
    let tasks = ports.tasks.clone();
    // DataDogLogger's stop is async and the eviction effect is a plain Fn, so the stop runs on the tracker
    let stop: RemovalEffect<Arc<DatadogLogger>> = Arc::new(move |logger: Arc<DatadogLogger>| {
        spawn_tracked(&tasks, async move { batch::stop(&logger).await });
    });
    DynamicLoggerCache::new(stop, Arc::clone(&ports.clock))
}

pub(super) fn newrelic_cache(
    ports: &CatalogPorts,
) -> DynamicLoggerCache<Arc<NewRelicMetricsLogger>> {
    // the metrics logger's stop schedules its own final drain on its tracker
    let stop: RemovalEffect<Arc<NewRelicMetricsLogger>> =
        Arc::new(|logger: Arc<NewRelicMetricsLogger>| {
            if !logger.stop() {
                tracing::debug!("New Relic Metrics: the evicted logger could not drain");
            }
        });
    DynamicLoggerCache::new(stop, Arc::clone(&ports.clock))
}

pub(super) fn datadog(
    catalog: &CallbackLoggers,
    params: &BTreeMap<String, String>,
) -> Option<Arc<DatadogLogger>> {
    let deps = DatadogDeps {
        transport: Arc::clone(&catalog.ports.datadog),
        clock: Arc::new(SystemClock),
        ids: uuid_id,
        tasks: Some(catalog.ports.tasks.clone()),
    };
    let team_scoped = DATADOG_TEAM_KEYS
        .iter()
        .any(|key| params.get(*key).is_some_and(|value| !value.is_empty()));
    if !team_scoped {
        return global_datadog(catalog, deps);
    }
    // no config section reads datadog_params or datadog_use_v1, so both keep their defaults
    let settings = DatadogTeamSettings {
        params: DatadogInitParams::default(),
        use_v1: false,
    };
    get_datadog_logger_for_request(
        params,
        &catalog.datadog_cache,
        catalog.ports.environment.as_ref(),
        deps,
        settings,
    )
    .inspect_err(|error| tracing::error!("{INIT_ERROR}: {error}"))
    .ok()
}

// the one env-credential DataDogLogger, built on first use and reused after
fn global_datadog(catalog: &CallbackLoggers, deps: DatadogDeps) -> Option<Arc<DatadogLogger>> {
    let mut global = catalog
        .datadog
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(logger) = global.as_ref() {
        return Some(Arc::clone(logger));
    }
    let environment = catalog.ports.environment.as_ref();
    let logger = DatadogLogger::new(&DatadogInit::default(), environment, deps)
        .inspect_err(|error| tracing::error!("{INIT_ERROR}: {error}"))
        .ok()?;
    *global = Some(Arc::clone(&logger));
    Some(logger)
}

// without a team key the arm goes to _maybe_construct_otel_v2 and the trace logger, which the OTel tasks own
pub(super) fn newrelic(
    catalog: &CallbackLoggers,
    params: &BTreeMap<String, String>,
) -> Option<Arc<NewRelicMetricsLogger>> {
    let team_scoped = params
        .get(NEWRELIC_TEAM_KEY)
        .is_some_and(|key| !key.is_empty());
    if !team_scoped {
        return None;
    }
    let deps = NewRelicDeps {
        transport: Arc::clone(&catalog.ports.newrelic),
        clock: system_clock(),
        sleeper: Arc::clone(&catalog.ports.sleeper),
        flush_interval: catalog.batch.flush_interval,
        tasks: catalog.ports.tasks.clone(),
    };
    newrelic_logger_for_request(params, &catalog.newrelic_cache, deps)
        .inspect_err(|error| tracing::error!("{INIT_ERROR}: {error}"))
        .ok()
}
