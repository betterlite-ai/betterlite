pub mod shadow;

use std::collections::BTreeMap;
use std::future::{Ready, ready};
use std::sync::Arc;

use betterlite_config::collector::{TracebackPolicy, load_collector_settings};
use betterlite_config::spend_storage::SpendUpdates;
use betterlite_config::spend_storage::callbacks::load_spend_callback_settings;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::spend_attribution::access_groups::ServedDeployments;
use betterlite_interactions::poll_settings::PollSettingsError;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::collector_producer::SpendEventProducer;
use betterlite_logging::end_user::EndUserCostTrackingSettings;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_server_inference::shadow_eval_job_loading::cache::Clock as JobsCacheClock;
use betterlite_server_inference::shadow_eval_job_loading::loader::ShadowJobLoader;
use betterlite_server_inference::shadow_eval_logger::logger::{
    SHADOW_EVAL_CALLBACK_NAME, ShadowEvalDeps, ShadowEvalLogger,
};
use betterlite_server_inference::shadow_eval_logger::traits::{
    ShadowEvaluation, ShadowRouterAliases, WallClock,
};
use betterlite_server_inference::shadow_evaluation::pipeline::FunnelRecorder;
use chrono::Utc;
use indexmap::IndexMap;
use num_traits::ToPrimitive as _;
use tokio::sync::{Mutex, watch};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use self::shadow::{ShadowSpend, ShadowSpendCounter, StoreShadowTables};
use super::callbacks::logger::{ProxyDbLogger, in_process_fallback};
use super::callbacks::ports::{
    CallbackAlerts, CallbackCounters, CallbackSettings, CallbackSpendWrite, SpendCacheUpdates,
};
use super::callbacks::tracker::CostTracker;
use crate::spend::estimates::ports::Clock;
use crate::spend::failure::enrich::FailureIdentityLookup;
use crate::spend::settlement::ports::{CounterBatchScope, ReservationSettlement};
use crate::spend_cache_update::cache::SpendCache;

// Everything the tracker needs besides the registry and the collector: the caller owns these instances.
pub struct SpendTrackerParts {
    pub write: Arc<dyn CallbackSpendWrite>,
    pub counters: Arc<dyn CallbackCounters>,
    pub cache: Arc<dyn SpendCache>,
    pub batch: Arc<dyn CounterBatchScope>,
    pub updates: Option<Arc<dyn SpendCacheUpdates>>,
    pub alerts: Arc<dyn CallbackAlerts>,
    pub identity: Option<Arc<dyn FailureIdentityLookup>>,
    pub deployments: Option<Arc<dyn ServedDeployments>>,
    pub cache_configured: bool,
}

// The shadow eval pieces B4084's router, B4083's funnel queue and B4085's pipeline entry hand B118's logger.
pub struct ShadowEvalStartup {
    pub router: Arc<dyn ShadowRouterAliases>,
    pub funnel: Arc<dyn FunnelRecorder>,
    pub evaluation: Arc<dyn ShadowEvaluation>,
}

pub struct SpendStartup<'settings> {
    pub database: Option<Arc<PostgresStore>>,
    pub settlement: Arc<dyn ReservationSettlement>,
    // B8660's pair: the shadow eval loader counts its starts against the write side.
    pub shadow_spend: ShadowSpend,
    // none means this pod has no shadow eval pieces wired yet, so no ShadowEvalLogger registers.
    pub shadow_eval: Option<ShadowEvalStartup>,
    pub parts: Option<SpendTrackerParts>,
    pub picker: SpendSettings<'settings>,
}

// The config values the callback reads; the polling flag loads from the environment inside start.
pub struct SpendSettings<'settings> {
    pub registry: &'settings mut CallbackRegistry,
    pub environment: &'settings BTreeMap<String, String>,
    pub spend_updates: SpendUpdates,
    pub store_bodies: bool,
    pub end_user: EndUserCostTrackingSettings,
    pub tasks: TaskTracker,
    pub clock: Arc<dyn Clock>,
    pub tracebacks: watch::Receiver<TracebackPolicy>,
}

#[derive(Debug, thiserror::Error)]
pub enum CallbackSettingsError {
    #[error("background interaction polling: {0}")]
    Polling(#[from] PollSettingsError),
}

// The producer B8662 stores in Shared and B8613 drains on shutdown.
pub struct SpendProducerHandle {
    producer: Arc<Mutex<SpendEventProducer>>,
}

impl SpendProducerHandle {
    pub async fn drain(&self) {
        self.producer.lock().await.close().await;
        tracing::info!("spend collector: producer flushed on shutdown");
    }
}

// cost_tracking: the callback, the async-success entry and the shadow eval hook exist only beside a database
pub fn start(mut inputs: SpendStartup<'_>) -> Ready<Option<SpendProducerHandle>> {
    if inputs.database.is_none() {
        return ready(None);
    }
    register_shadow_if_wired(&mut inputs);
    connect(inputs)
}

// the shadow eval success logger registers beside the spend callback when both are wired
fn register_shadow_if_wired(inputs: &mut SpendStartup<'_>) {
    let (Some(database), Some(shadow)) = (&inputs.database, &inputs.shadow_eval) else {
        return;
    };
    register_shadow_eval(
        &mut *inputs.picker.registry,
        &inputs.picker.tasks,
        database,
        &inputs.shadow_spend,
        shadow,
    );
}

// the tracker and the producer the callback registers, neither of which starts without its ports
fn connect(inputs: SpendStartup<'_>) -> Ready<Option<SpendProducerHandle>> {
    let Some(parts) = inputs.parts else {
        tracing::error!("the spend callback cannot start without its settlement and cache ports");
        return ready(None);
    };
    let settings = match callback_settings(&inputs.picker, parts.cache_configured) {
        Ok(settings) => settings,
        Err(error) => {
            tracing::error!(%error, "the spend callback settings do not load");
            return ready(None);
        }
    };
    let tracker = Arc::new(CostTracker {
        settings,
        reservations: Arc::clone(&inputs.settlement),
        batch: parts.batch,
        cache: parts.cache,
        counters: parts.counters,
        write: parts.write,
        updates: parts.updates,
        alerts: parts.alerts,
        identity: parts.identity,
        deployments: parts.deployments,
        clock: Arc::clone(&inputs.picker.clock),
        tracebacks: inputs.picker.tracebacks.clone(),
        tasks: inputs.picker.tasks.clone(),
    });
    let producer = build_producer(&inputs.picker, Arc::clone(&tracker));
    let shutdown = CancellationToken::new();
    let logger = Arc::new(ProxyDbLogger::new(
        tracker,
        producer.as_ref().map(Arc::clone),
        shutdown,
    ));
    register(inputs.picker.registry, logger);
    ready(producer.map(|started| SpendProducerHandle { producer: started }))
}

fn callback_settings(
    picker: &SpendSettings<'_>,
    cache_configured: bool,
) -> Result<CallbackSettings, CallbackSettingsError> {
    let polling = load_spend_callback_settings(picker.environment)?;
    Ok(CallbackSettings {
        spend_updates: picker.spend_updates,
        store_bodies: picker.store_bodies,
        cache_configured,
        polling,
        end_user: picker.end_user,
    })
}

fn build_producer(
    picker: &SpendSettings<'_>,
    tracker: Arc<CostTracker>,
) -> Option<Arc<Mutex<SpendEventProducer>>> {
    let collector = match load_collector_settings(picker.environment) {
        Ok(collector) => collector,
        Err(error) => {
            tracing::error!(%error, "the spend collector settings do not load");
            return None;
        }
    };
    match SpendEventProducer::build(&collector, in_process_fallback(tracker), &picker.tasks) {
        Ok(producer) => producer.map(|started| Arc::new(Mutex::new(started))),
        Err(error) => {
            tracing::error!(%error, "the spend collector producer could not start");
            None
        }
    }
}

// add_litellm_callback and add_litellm_async_success_callback: one identity, two lists
fn register(registry: &mut CallbackRegistry, logger: Arc<ProxyDbLogger>) {
    let identity = CallbackIdentity {
        class_name: super::callbacks::logger::CALLBACK_NAME.to_owned(),
        attributes: IndexMap::new(),
    };
    let sink = CallbackSink::Logger(logger);
    let _callbacks = registry.register(identity.clone(), sink.clone(), CallbackList::Callbacks);
    let _success = registry.register(identity, sink, CallbackList::Success);
}

// add_litellm_callback(ShadowEvalLogger()): the success list alone, since the hook has no sync event
fn register_shadow_eval(
    registry: &mut CallbackRegistry,
    tasks: &TaskTracker,
    database: &Arc<PostgresStore>,
    spend: &ShadowSpend,
    shadow: &ShadowEvalStartup,
) {
    let tables = Arc::new(StoreShadowTables {
        store: Arc::clone(database),
    });
    let counter = ShadowSpendCounter {
        write: Arc::clone(&spend.write_spend),
    };
    // the jobs cache's TTL clock: unix seconds, the same reading on every pod
    let clock: JobsCacheClock = Arc::new(|| Utc::now().timestamp().to_f64().unwrap_or_default());
    let loader = match ShadowJobLoader::new(Some(tables), counter, clock) {
        Ok(loader) => loader,
        Err(error) => {
            tracing::error!(%error, "the shadow eval jobs cache could not start");
            return;
        }
    };
    let logger: Arc<dyn CallbackLogger> = Arc::new(ShadowEvalLogger::new(ShadowEvalDeps {
        jobs: Arc::new(loader),
        funnel: Arc::clone(&shadow.funnel),
        router: Arc::clone(&shadow.router),
        evaluation: Arc::clone(&shadow.evaluation),
        clock: Arc::new(WallClock),
        tasks: tasks.clone(),
    }));
    let identity = CallbackIdentity {
        class_name: SHADOW_EVAL_CALLBACK_NAME.to_owned(),
        attributes: IndexMap::new(),
    };
    let _shadow = registry.register(
        identity,
        CallbackSink::Logger(logger),
        CallbackList::Success,
    );
}

mod tests;
