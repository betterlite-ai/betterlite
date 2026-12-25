use std::sync::Arc;

use betterlite_server_base::audit_events::callbacks::{AuditCallbackFuture, AuditTaskSpawner};
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use betterlite_server_base::audit_events::sink::{AuditEventSink, ObjectAuditLog};

use super::ports::{TeamCreateAudit, TeamCreateAuditEntry};

// asyncio.create_task(create_audit_log_for_update(...)): the event is created off the response path.
pub struct SinkTeamCreateAudit {
    pub sink: Arc<AuditEventSink>,
    pub spawner: Arc<dyn AuditTaskSpawner>,
}

impl TeamCreateAudit for SinkTeamCreateAudit {
    fn is_enabled(&self) -> bool {
        self.sink.settings.is_audit_logging_enabled(None)
    }

    fn schedule(&self, entry: &TeamCreateAuditEntry<'_>) {
        let sink = Arc::clone(&self.sink);
        let object_id = entry.object_id.to_owned();
        let after_value = entry.after_value.to_owned();
        let caller = entry.caller.clone();
        let header = entry.litellm_changed_by.map(str::to_owned);
        let admin_name = entry.litellm_proxy_admin_name.map(str::to_owned);
        let task: AuditCallbackFuture = Box::pin(async move {
            sink.create_object_audit_log(ObjectAuditLog {
                object_id: &object_id,
                action: AuditAction::Created,
                litellm_changed_by: header.as_deref(),
                caller: &caller,
                litellm_proxy_admin_name: admin_name.as_deref(),
                table_name: AuditTable::Team,
                before_value: None,
                after_value: Some(&after_value),
            })
            .await;
        });
        self.spawner.spawn(task);
    }
}
