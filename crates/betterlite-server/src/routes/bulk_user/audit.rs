mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::audit_events::sink::{AuditEventSink, ObjectAuditLog};
use betterlite_server_base::key_fields::decode::to_object;
use betterlite_server_management::key_events::audit::KeyEventAudit;
use betterlite_server_management::user_bulk_create::audit::{AuditError, CreationAudit};
use betterlite_server_management::user_bulk_create::ports::AuditRow;
use betterlite_server_management::user_bulk_delete::audit::{
    UserAuditFailure, UserDeletionAudit, user_row_dump,
};

use crate::state::ServerState;
use crate::state::audit_sink;

pub(super) struct Audits {
    pub users: Users,
    pub keys: KeyEventAudit,
}

pub(super) struct Users(Arc<AuditEventSink>);

pub(super) fn build(state: &Arc<ServerState>) -> Audits {
    let parts = audit_sink::Slot::parts(state);
    Audits {
        users: Users(Arc::clone(&parts.sink)),
        keys: parts.key_audit(),
    }
}

#[async_trait]
impl CreationAudit for Users {
    async fn created(
        &self,
        user: &AuditRow,
        caller: &CallerIdentity,
        admin_name: &str,
    ) -> Result<(), AuditError> {
        let mut fields = to_object(user)?;
        fields.retain(|_, value| !matches!(value, JsonData::Null));
        let after = serde_json::to_string(&fields)?;
        self.0
            .create_object_audit_log(ObjectAuditLog {
                object_id: &user.user_id,
                action: AuditAction::Created,
                litellm_changed_by: caller.user_id.as_deref(),
                caller,
                litellm_proxy_admin_name: Some(admin_name),
                table_name: AuditTable::User,
                before_value: None,
                after_value: Some(&after),
            })
            .await;
        Ok(())
    }
}

#[async_trait]
impl UserDeletionAudit for Users {
    async fn create_deleted_user_audit(
        &self,
        user: &LiteLLMUserTable,
        caller: &CallerIdentity,
        admin_name: Option<&str>,
        changed_by: Option<&str>,
    ) -> Result<(), UserAuditFailure> {
        let before = user_row_dump(user).map_err(UserAuditFailure::Encode)?;
        self.0
            .create_object_audit_log(ObjectAuditLog {
                object_id: &user.user_id,
                action: AuditAction::Deleted,
                litellm_changed_by: changed_by,
                caller,
                litellm_proxy_admin_name: admin_name,
                table_name: AuditTable::User,
                before_value: Some(&before),
                after_value: None,
            })
            .await;
        Ok(())
    }
}
