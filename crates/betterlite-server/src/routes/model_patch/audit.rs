use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_server_base::audit_events::callbacks::{
    AuditCallbackDispatcher, AuditCallbackError, AuditCallbackFuture, AuditCallbackRegistry,
    AuditLogCallback, AuditTaskSpawner, TrackerSpawner,
};
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::audit_events::settings::{AuditSettings, ConfiguredAuditSettings};
use betterlite_server_base::audit_events::sink::{
    AuditEventSink, ObjectAuditLog, SystemAuditClock,
};
use betterlite_server_management::audit::repository::PostgresAuditLogRepository;
use betterlite_server_management::model_patch::ports::{PatchAudit, PatchAuditEntry};
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use crate::state::ServerState;

// create_object_audit_log as asyncio.create_task ran it: scheduled on the route's tracker, never awaited by the request.
pub(super) struct SinkAudit {
    pub(super) sink: Option<Arc<AuditEventSink>>,
    pub(super) spawner: Arc<dyn AuditTaskSpawner>,
    pub(super) caller: CallerIdentity,
}

impl PatchAudit for SinkAudit {
    #[cfg_attr(test, mutants::skip)]
    fn schedule(&self, entry: PatchAuditEntry) {
        let Some(sink) = self.sink.clone() else {
            return;
        };
        let spawner = Arc::clone(&self.spawner);
        let caller = self.caller.clone();
        let task: AuditCallbackFuture = Box::pin(async move {
            sink.create_object_audit_log(ObjectAuditLog {
                object_id: &entry.model_id,
                action: AuditAction::Updated,
                litellm_changed_by: entry.litellm_changed_by.as_deref(),
                caller: &caller,
                litellm_proxy_admin_name: Some(LITELLM_PROXY_ADMIN_NAME),
                table_name: AuditTable::ProxyModel,
                before_value: Some(&entry.before_value),
                after_value: Some(&entry.after_value),
            })
            .await;
        });
        spawner.spawn(task);
    }
}

// B065's sink over the writer's audit table; callbacks wait for their own task owners.
#[cfg_attr(test, mutants::skip)]
pub(super) fn object_audit(
    store: &Arc<PostgresStore>,
    state: &Arc<ServerState>,
) -> Arc<AuditEventSink> {
    let settings: Arc<dyn AuditSettings> = Arc::new(ConfiguredAuditSettings {
        config: state.config.sections.audit_events.clone(),
        callbacks: Vec::new(),
    });
    Arc::new(AuditEventSink {
        settings,
        callbacks: Arc::new(AuditCallbackDispatcher::new(
            Arc::new(NoCallbacks),
            Arc::new(TrackerSpawner {
                tasks: TaskTracker::new(),
            }),
        )),
        repository: Arc::new(PostgresAuditLogRepository {
            store: store.as_ref().clone(),
        }),
        clock: Arc::new(SystemAuditClock),
        new_id: Arc::new(|| Uuid::new_v4().to_string()),
    })
}

struct NoCallbacks;

impl AuditCallbackRegistry for NoCallbacks {
    #[cfg_attr(test, mutants::skip)]
    fn resolve(&self, _name: &str) -> Option<Arc<dyn AuditLogCallback>> {
        None
    }

    #[cfg_attr(test, mutants::skip)]
    fn build_dedicated_s3_logger(
        &self,
        _params: &JsonValue,
    ) -> Result<Arc<dyn AuditLogCallback>, AuditCallbackError> {
        Err(AuditCallbackError::Failed)
    }
}
