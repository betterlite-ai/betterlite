use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use futures_util::stream::{self, StreamExt as _};

use super::error::UserBatchError;
use super::service::ChangeContext;
use crate::audit::service::AuditService;
use crate::key_events::audit::KeyEventAudit;
use crate::key_events::deleted::create_key_deleted_audit_logs;
use crate::key_events::types::KeyEventCaller;
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::audit_events::sink::ObjectAuditLog;

pub const AUDIT_LOG_CONCURRENCY: usize = 10;

#[derive(Debug, thiserror::Error)]
pub enum UserAuditFailure {
    #[error("the deleted user row cannot be encoded")]
    Encode(#[source] serde_json::Error),
    #[error("the user audit sink refused the record")]
    Sink,
}

pub trait DeletedKeyAudit: Send + Sync {
    fn schedule_deleted(
        &self,
        keys: &[LiteLLMVerificationToken],
        caller: &KeyEventCaller,
        changed_by: Option<&str>,
    ) -> Result<(), UserBatchError>;
}

// KeyManagementEventHooks.create_key_deleted_audit_logs, which owns the row shape and the enabled check
pub struct KeyEventDeletedAudit<'deps> {
    pub audit: &'deps KeyEventAudit,
}

impl DeletedKeyAudit for KeyEventDeletedAudit<'_> {
    fn schedule_deleted(
        &self,
        keys: &[LiteLLMVerificationToken],
        caller: &KeyEventCaller,
        changed_by: Option<&str>,
    ) -> Result<(), UserBatchError> {
        create_key_deleted_audit_logs(
            self.audit,
            keys.iter()
                .cloned()
                .map(Ok::<LiteLLMVerificationToken, serde_json::Error>),
            caller,
            changed_by,
        )?;
        Ok(())
    }
}

#[async_trait]
pub trait UserDeletionAudit: Send + Sync {
    async fn create_deleted_user_audit(
        &self,
        user: &LiteLLMUserTable,
        caller: &CallerIdentity,
        admin_name: Option<&str>,
        changed_by: Option<&str>,
    ) -> Result<(), UserAuditFailure>;
}

// UserManagementEventHooks.create_internal_user_audit_log(action="deleted")
pub struct AuditServiceUserDeletion<'deps> {
    pub service: &'deps AuditService,
}

#[async_trait]
impl UserDeletionAudit for AuditServiceUserDeletion<'_> {
    async fn create_deleted_user_audit(
        &self,
        user: &LiteLLMUserTable,
        caller: &CallerIdentity,
        admin_name: Option<&str>,
        changed_by: Option<&str>,
    ) -> Result<(), UserAuditFailure> {
        let before_value = user_row_dump(user).map_err(UserAuditFailure::Encode)?;
        self.service
            .create_object_audit_log(ObjectAuditLog {
                object_id: &user.user_id,
                action: AuditAction::Deleted,
                litellm_changed_by: changed_by,
                caller,
                litellm_proxy_admin_name: admin_name,
                table_name: AuditTable::User,
                before_value: Some(&before_value),
                after_value: None,
            })
            .await;
        Ok(())
    }
}

// user.model_dump_json(exclude_none=True)
pub fn user_row_dump(user: &LiteLLMUserTable) -> Result<String, serde_json::Error> {
    let mut value = serde_json::to_value(user)?;
    exclude_row_none(&mut value);
    serde_json::to_string(&value)
}

fn exclude_row_none(value: &mut JsonValue) {
    let JsonValue::Object(fields) = value else {
        return;
    };
    fields.retain(|_, field| !field.is_null());
    if let Some(permission) = fields.get_mut("object_permission") {
        let JsonValue::Object(permission_fields) = permission else {
            return;
        };
        permission_fields.retain(|_, field| !field.is_null());
    }
}

// _bounded: one deleted-user audit per candidate, at most ten in flight, outcomes in input order
pub async fn bounded_user_audits(
    audit: &dyn UserDeletionAudit,
    users: &[LiteLLMUserTable],
    caller: &CallerIdentity,
    change: &ChangeContext<'_>,
) -> Vec<Result<(), UserAuditFailure>> {
    let mut outcomes: Vec<(usize, Result<(), UserAuditFailure>)> = stream::iter(
        users
            .iter()
            .cloned()
            .enumerate()
            .map(|(index, user)| async move {
                let outcome = audit
                    .create_deleted_user_audit(&user, caller, change.admin_name, change.changed_by)
                    .await;
                (index, outcome)
            }),
    )
    .buffer_unordered(AUDIT_LOG_CONCURRENCY)
    .collect()
    .await;
    outcomes.sort_by_key(|(index, _)| *index);
    outcomes.into_iter().map(|(_, outcome)| outcome).collect()
}
