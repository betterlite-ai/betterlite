use std::sync::Arc;

use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_server_base::audit_events::callbacks::{AuditCallbackFuture, AuditTaskSpawner};
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::audit_events::sink::{AuditEventSink, ObjectAuditLog};

use crate::team_member_writes::error::MemberWriteError;
use crate::user_bulk_delete::audit::user_row_dump;

// _schedule_team_member_add_audit_logs' created-user half; the membership record reuses B1207's port.
pub trait CreatedUserAudit: Send + Sync {
    fn schedule(
        &self,
        user: &LiteLLMUserTable,
        caller: &CallerIdentity,
        admin_name: Option<&str>,
    ) -> Result<(), MemberWriteError>;
}

// create_object_audit_log(action="created", table_name="LiteLLM_UserTable") for a user the add inserted
pub struct SinkCreatedUserAudit {
    pub sink: Arc<AuditEventSink>,
    pub spawner: Arc<dyn AuditTaskSpawner>,
}

impl CreatedUserAudit for SinkCreatedUserAudit {
    fn schedule(
        &self,
        user: &LiteLLMUserTable,
        caller: &CallerIdentity,
        admin_name: Option<&str>,
    ) -> Result<(), MemberWriteError> {
        if !self.sink.settings.is_audit_logging_enabled(None) {
            return Ok(());
        }
        // LiteLLM evaluates safe_dumps before create_task, so a failure reaches the route
        let after_value = user_row_dump(user).map_err(|source| MemberWriteError::Internal {
            message: source.to_string(),
        })?;
        let sink = Arc::clone(&self.sink);
        let event_caller = caller.clone();
        let object_id = user.user_id.clone();
        let owned_admin = admin_name.map(str::to_owned);
        let task: AuditCallbackFuture = Box::pin(async move {
            sink.create_object_audit_log(ObjectAuditLog {
                object_id: &object_id,
                action: AuditAction::Created,
                litellm_changed_by: None,
                caller: &event_caller,
                litellm_proxy_admin_name: owned_admin.as_deref(),
                table_name: AuditTable::User,
                before_value: None,
                after_value: Some(&after_value),
            })
            .await;
        });
        self.spawner.spawn(task);
        Ok(())
    }
}
