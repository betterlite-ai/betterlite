use std::sync::Arc;

use betterlite_logging::private_json::error::PrivateJsonError;
use betterlite_server_base::audit_events::callbacks::{AuditCallbackFuture, AuditTaskSpawner};
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use betterlite_server_base::audit_events::settings::AuditSettings as _;
use betterlite_server_base::audit_events::sink::{AuditEventSink, ObjectAuditLog};

use crate::team_membership_effects::audit::{TeamMembershipAudit, members_audit_value};

// _schedule_team_membership_audit_log's seam; the sink write is B10140's, scheduled here because the
// server has no AuditService assembly yet
pub trait MembershipAudit: Send + Sync {
    fn schedule(&self, entry: &TeamMembershipAudit<'_>) -> Result<(), PrivateJsonError>;
}

pub struct SinkMembershipAudit {
    pub sink: Arc<AuditEventSink>,
    pub spawner: Arc<dyn AuditTaskSpawner>,
}

impl MembershipAudit for SinkMembershipAudit {
    fn schedule(&self, entry: &TeamMembershipAudit<'_>) -> Result<(), PrivateJsonError> {
        if !self.sink.settings.is_audit_logging_enabled(None) {
            return Ok(());
        }
        if entry.before_members == entry.after_members {
            return Ok(());
        }
        // LiteLLM evaluates both values before asyncio.create_task, so a failure reaches the route
        let before_value = members_audit_value(entry.team_alias, entry.before_members)?;
        let after_value = members_audit_value(entry.team_alias, entry.after_members)?;
        let sink = Arc::clone(&self.sink);
        let team_id = entry.team_id.to_owned();
        let caller = entry.caller.clone();
        let admin_name = entry.litellm_proxy_admin_name.map(str::to_owned);
        let task: AuditCallbackFuture = Box::pin(async move {
            sink.create_object_audit_log(ObjectAuditLog {
                object_id: &team_id,
                action: AuditAction::Updated,
                litellm_changed_by: None,
                caller: &caller,
                litellm_proxy_admin_name: admin_name.as_deref(),
                table_name: AuditTable::Team,
                before_value: Some(&before_value),
                after_value: Some(&after_value),
            })
            .await;
        });
        self.spawner.spawn(task);
        Ok(())
    }
}
