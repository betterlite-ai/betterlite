use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_config::sections::audit_events::Settings as AuditEventsSettings;
use betterlite_config::types::Config;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_server_base::audit_events::callbacks::{
    AuditCallbackDelivery, AuditCallbackFuture, AuditTaskSpawner,
};
use betterlite_server_base::audit_events::payload::AuditLogPayload;
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::audit_events::settings::{AuditSettings, ConfiguredAuditSettings};
use betterlite_server_base::audit_events::sink::{
    AuditClock, AuditEventSink, AuditLogRepository, AuditRepositoryError, SystemAuditClock,
};
use betterlite_server_management::audit::repository::PostgresAuditLogRepository;
use betterlite_server_management::key_events::audit::{
    KeyAuditScheduler, KeyEventAudit, SinkScheduler,
};
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use crate::server::inputs::AuditServiceSlot;
use crate::state::ServerState;
use crate::state::shared::Shared;

pub(crate) mod tests;

// The audit pipeline every management route shares: one sink, one spawner over the server's tracker, and the key-event audit built on both.
pub struct Parts {
    pub(crate) settings: Arc<dyn AuditSettings>,
    pub(crate) clock: Arc<dyn AuditClock>,
    pub(crate) new_id: Arc<dyn Fn() -> String + Send + Sync>,
    pub(crate) spawner: Arc<dyn AuditTaskSpawner>,
    pub(crate) sink: Arc<AuditEventSink>,
    pub(crate) scheduler: Arc<dyn KeyAuditScheduler>,
    // the AuditService start built; the sink delivers through it, and in-memory outputs leave it empty
    pub(crate) service: Arc<AuditServiceSlot>,
    // the tracker the spawner reads, so a route test can hand in the tracker it drains
    pub(crate) tasks: Arc<Mutex<TaskTracker>>,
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

    // built once with Shared over the started service (its settings win over the config's), the database the rows go to and the server's tracker
    pub(crate) fn build(
        config: &AuditEventsSettings,
        store: Option<&Arc<PostgresStore>>,
        service: &Arc<AuditServiceSlot>,
        tasks: TaskTracker,
    ) -> Self {
        let settings: Arc<dyn AuditSettings> = Arc::new(ConfiguredAuditSettings {
            config: service
                .get()
                .map_or_else(|| config.clone(), |started| started.settings.config.clone()),
            callbacks: Vec::new(),
        });
        let clock: Arc<dyn AuditClock> = Arc::new(SystemAuditClock);
        let new_id: Arc<dyn Fn() -> String + Send + Sync> = Arc::new(|| Uuid::new_v4().to_string());
        let tasks = Arc::new(Mutex::new(tasks));
        let spawner: Arc<dyn AuditTaskSpawner> = Arc::new(SlotSpawner {
            tasks: Arc::clone(&tasks),
        });
        let repository: Arc<dyn AuditLogRepository> = Arc::new(Repository {
            store: store.map(|handle| handle.as_ref().clone()),
        });
        let sink = Arc::new(AuditEventSink {
            settings: Arc::clone(&settings),
            callbacks: Arc::new(ServiceDelivery {
                service: Arc::clone(service),
            }),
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
            service: Arc::clone(service),
            tasks,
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

// create_audit_log_for_update's callback half: the started service walks litellm.audit_log_callbacks; an empty slot delivers nothing
struct ServiceDelivery {
    service: Arc<AuditServiceSlot>,
}

impl AuditCallbackDelivery for ServiceDelivery {
    fn deliver(&self, settings: &dyn AuditSettings, payload: &AuditLogPayload) {
        if let Some(service) = self.service.get() {
            service.deliver(settings, payload);
        }
    }
}

// The server's handle on the one audit pipeline Shared built, so every route shares one sink and one spawner
pub struct Slot {
    pub parts: Arc<Parts>,
}

impl Slot {
    #[must_use]
    pub(crate) fn new(_config: &Config, shared: &Shared) -> Self {
        Self {
            parts: Arc::clone(&shared.audit),
        }
    }

    // A route test hands in the tracker it drains, so the writes it schedules finish before it reads the rows
    pub(crate) fn parts_with_tracker(state: &Arc<ServerState>, tasks: &TaskTracker) -> Arc<Parts> {
        let parts = Arc::clone(&state.audit_sink.parts);
        *parts.tasks.lock().unwrap_or_else(PoisonError::into_inner) = tasks.clone();
        parts
    }
}
