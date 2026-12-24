use std::sync::Arc;

use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_server_base::audit_events::callbacks::{AuditCallbackFuture, AuditTaskSpawner};
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::audit_events::record::AuditRecordError;
use betterlite_server_base::audit_events::sink::{AuditEventSink, ObjectAuditLog};

use crate::user_bulk_delete::audit::user_row_dump;

#[derive(Debug, thiserror::Error)]
pub enum UserAuditError {
    #[error("the user row cannot be encoded")]
    Encode(#[from] serde_json::Error),
    #[error("the user audit record cannot be built")]
    Record(#[from] AuditRecordError),
}

// the row an audit line is about, the caller it was made by, and the header's changed-by
pub struct UserAuditSubject<'subject> {
    pub user: &'subject LiteLLMUserTable,
    pub caller: &'subject CallerIdentity,
    pub changed_by: Option<&'subject str>,
}

// UserManagementEventHooks.create_internal_user_audit_log with the table fixed to the user table
pub trait UserAudit: Send + Sync {
    fn enabled(&self) -> bool;

    fn schedule_created(&self, subject: &UserAuditSubject<'_>) -> Result<(), UserAuditError>;

    fn schedule_deleted(&self, subject: &UserAuditSubject<'_>) -> Result<(), UserAuditError>;
}

// create_object_audit_log(action=..., table_name="LiteLLM_UserTable") on the proxy's task tracker
pub struct SinkUserAudit {
    pub sink: Arc<AuditEventSink>,
    pub spawner: Arc<dyn AuditTaskSpawner>,
    pub litellm_proxy_admin_name: Option<String>,
}

impl UserAudit for SinkUserAudit {
    fn enabled(&self) -> bool {
        self.sink.settings.is_audit_logging_enabled(None)
    }

    fn schedule_created(&self, subject: &UserAuditSubject<'_>) -> Result<(), UserAuditError> {
        // LiteLLM evaluates safe_dumps before create_task, so a failure reaches the hook's warning
        let after_value = user_row_dump(subject.user)?;
        self.schedule(subject, AuditAction::Created, None, Some(after_value));
        Ok(())
    }

    fn schedule_deleted(&self, subject: &UserAuditSubject<'_>) -> Result<(), UserAuditError> {
        let before_value = user_row_dump(subject.user)?;
        let after_value = String::from("{}");
        self.schedule(
            subject,
            AuditAction::Deleted,
            Some(before_value),
            Some(after_value),
        );
        Ok(())
    }
}

impl SinkUserAudit {
    fn schedule(
        &self,
        subject: &UserAuditSubject<'_>,
        action: AuditAction,
        before_value: Option<String>,
        after_value: Option<String>,
    ) {
        if !self.enabled() {
            return;
        }
        let sink = Arc::clone(&self.sink);
        let event_caller = subject.caller.clone();
        let object_id = subject.user.user_id.clone();
        let changed_by = subject.changed_by.map(str::to_owned);
        let admin_name = self.litellm_proxy_admin_name.clone();
        let task: AuditCallbackFuture = Box::pin(async move {
            sink.create_object_audit_log(ObjectAuditLog {
                object_id: &object_id,
                action,
                litellm_changed_by: changed_by.as_deref(),
                caller: &event_caller,
                litellm_proxy_admin_name: admin_name.as_deref(),
                table_name: AuditTable::User,
                before_value: before_value.as_deref(),
                after_value: after_value.as_deref(),
            })
            .await;
        });
        self.spawner.spawn(task);
    }
}
