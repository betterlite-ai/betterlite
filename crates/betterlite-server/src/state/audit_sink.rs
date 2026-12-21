use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_server_base::audit_events::callbacks::{
    AuditCallbackDispatcher, AuditCallbackError, AuditCallbackFuture, AuditCallbackRegistry,
    AuditLogCallback, AuditTaskSpawner,
};
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::audit_events::settings::{AuditSettings, ConfiguredAuditSettings};
use betterlite_server_base::audit_events::sink::{
    AuditClock, AuditEventSink, AuditLogRepository, AuditRepositoryError, SystemAuditClock,
};
use betterlite_server_management::audit::repository::PostgresAuditLogRepository;
use betterlite_server_management::key_events::audit::{
    KeyAuditScheduler, KeyEventAudit, SinkScheduler,
};
use chrono::DateTime;
use jiff::tz::TimeZoneDatabase;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use crate::app::spend::cli_writer_store;
use crate::routing::budget_windows::PeriodParser;
use crate::routing::routing_budgets;
use crate::routing::routing_value_store::wall_clock;
use crate::state::ServerState;
use crate::state::shared::Shared;

mod tests;

// The audit pipeline every management route shares: one sink, one spawner over the server's tracker, and the key-event audit built on both.
pub(crate) struct Parts {
    pub(crate) settings: Arc<dyn AuditSettings>,
    pub(crate) clock: Arc<dyn AuditClock>,
    pub(crate) new_id: Arc<dyn Fn() -> String + Send + Sync>,
    pub(crate) spawner: Arc<dyn AuditTaskSpawner>,
    pub(crate) sink: Arc<AuditEventSink>,
    pub(crate) scheduler: Arc<dyn KeyAuditScheduler>,
}

struct SlotSpawner {
    tasks: Arc<Mutex<TaskTracker>>,
}

impl AuditTaskSpawner for SlotSpawner {
    fn spawn(&self, task: AuditCallbackFuture) {
        let tasks = self
            .tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        tasks.spawn(task);
    }
}

impl Parts {
    // KeyEventAudit is not Clone and a route owns the one it passes on, so the route gets a value over the shared parts.
    pub(crate) fn key_audit(&self) -> KeyEventAudit {
        KeyEventAudit {
            settings: Arc::clone(&self.settings),
            clock: Arc::clone(&self.clock),
            new_id: Arc::clone(&self.new_id),
            scheduler: Arc::clone(&self.scheduler),
            litellm_proxy_admin_name: Some(LITELLM_PROXY_ADMIN_NAME.to_owned()),
        }
    }

    fn build(state: &Arc<ServerState>, tasks: Arc<Mutex<TaskTracker>>) -> Self {
        let settings: Arc<dyn AuditSettings> = Arc::new(ConfiguredAuditSettings {
            config: state.config.sections.audit_events.clone(),
            callbacks: Vec::new(),
        });
        let clock: Arc<dyn AuditClock> = Arc::new(SystemAuditClock);
        let new_id: Arc<dyn Fn() -> String + Send + Sync> = Arc::new(|| Uuid::new_v4().to_string());
        let spawner: Arc<dyn AuditTaskSpawner> = Arc::new(SlotSpawner { tasks });
        let repository: Arc<dyn AuditLogRepository> = Arc::new(Repository {
            store: cli_writer_store(state).map(|store| store.as_ref().clone()),
        });
        let sink = Arc::new(AuditEventSink {
            settings: Arc::clone(&settings),
            callbacks: Arc::new(AuditCallbackDispatcher::new(
                Arc::new(NoCallbacks),
                Arc::clone(&spawner),
            )),
            repository,
            clock: Arc::clone(&clock),
            new_id: Arc::clone(&new_id),
        });
        let scheduler: Arc<dyn KeyAuditScheduler> = Arc::new(SinkScheduler {
            sink: Arc::clone(&sink),
            spawner: Arc::clone(&spawner),
        });
        Self {
            settings,
            clock,
            new_id,
            spawner,
            sink,
            scheduler,
        }
    }
}

// The writer's audit table; without a writer store the sink stays usable and logs each dropped row, as LiteLLM's prisma_client None path does.
pub(crate) struct Repository {
    pub(crate) store: Option<PostgresStore>,
}

#[async_trait]
impl AuditLogRepository for Repository {
    fn available(&self) -> bool {
        self.store.is_some()
    }

    async fn insert_audit_log(&self, record: &AuditLogRecord) -> Result<(), AuditRepositoryError> {
        let Some(store) = &self.store else {
            return Err(AuditRepositoryError::Unavailable);
        };
        PostgresAuditLogRepository {
            store: store.clone(),
        }
        .insert_audit_log(record)
        .await
    }
}

// B8872 owns the callback registry startup; until then a configured name resolves to nothing, as an unregistered logger does in LiteLLM.
struct NoCallbacks;

impl AuditCallbackRegistry for NoCallbacks {
    fn resolve(&self, _name: &str) -> Option<Arc<dyn AuditLogCallback>> {
        None
    }

    fn build_dedicated_s3_logger(
        &self,
        _params: &JsonValue,
    ) -> Result<Arc<dyn AuditLogCallback>, AuditCallbackError> {
        Err(AuditCallbackError::Failed)
    }
}

// The one audit pipeline, built on first use; the server hands it the tracker its shutdown drains, so audit writes finish before the process does.
pub struct Slot {
    pub(crate) tasks: Arc<Mutex<TaskTracker>>,
    installed: Mutex<Option<Arc<Parts>>>,
}

impl Slot {
    #[must_use]
    pub(crate) fn new(_config: &Config, _shared: &Shared) -> Self {
        Self {
            tasks: Arc::new(Mutex::new(TaskTracker::new())),
            installed: Mutex::new(None),
        }
    }

    // Reads what the one build stored; a route mounted in a test builds it, since a test never runs the server's install.
    pub(crate) fn parts(state: &Arc<ServerState>) -> Arc<Parts> {
        let slot = &state.audit_sink;
        let mut installed = slot
            .installed
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(parts) = installed.as_ref() {
            return Arc::clone(parts);
        }
        let built = Arc::new(Parts::build(state, Arc::clone(&slot.tasks)));
        *installed = Some(Arc::clone(&built));
        built
    }

    // A route test can supply the server tracker before startup has installed the slot.
    pub(crate) fn parts_with_tracker(state: &Arc<ServerState>, tasks: &TaskTracker) -> Arc<Parts> {
        let slot = &state.audit_sink;
        *slot.tasks.lock().unwrap_or_else(PoisonError::into_inner) = tasks.clone();
        Self::parts(state)
    }

    // The composition root installs the pipeline over the server's tracker, off the async thread since opening the store's pool blocks; every route then shares what it built.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) async fn install(state: &Arc<ServerState>, tasks: &TaskTracker) {
        let now = i64::try_from((state.executor.clock)())
            .ok()
            .and_then(DateTime::from_timestamp_secs)
            .unwrap_or(DateTime::UNIX_EPOCH);
        let database = state.cost_service.service.as_ref().map_or_else(
            |_error| TimeZoneDatabase::none(),
            |service| service.database.clone(),
        );
        let parser = PeriodParser {
            now,
            timezone: None,
            database: &database,
        };
        routing_budgets::install(state, tasks, parser, wall_clock()).await;
        if let Some(runtime) = &state.token_limits {
            runtime.start(tasks, Arc::downgrade(state));
        }
        *state
            .audit_sink
            .tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = tasks.clone();
        let server = Arc::clone(state);
        if tasks
            .spawn_blocking(move || Self::parts(&server))
            .await
            .is_err()
        {
            tracing::error!("the shared audit pipeline build did not finish");
        }
    }
}
