use std::sync::Arc;

use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_server_base::audit_events::callbacks::{AuditCallbackFuture, AuditTaskSpawner};
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::audit_events::sink::{AuditEventSink, ObjectAuditLog};
use betterlite_server_management::model_patch::ports::{PatchAudit, PatchAuditEntry};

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
