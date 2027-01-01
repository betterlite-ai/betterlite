use super::backend::Backend;
use async_trait::async_trait;
use betterlite_auth::auth_invalidation::{
    AuthInvalidation, error::InvalidationError, registry::MembershipInflight,
};
use betterlite_server_base::audit_events::{
    enums::{AuditAction, AuditTable},
    sink::{AuditEventSink, ObjectAuditLog},
};
use betterlite_server_management::{
    key_events::audit::KeyEventAudit,
    team_member_budgets::ports::{
        MemberBudgetAudit, MemberBudgetAuditEntry, MemberSpendInvalidation,
    },
};
use std::sync::Arc;

pub(super) struct Effects {
    pub invalidation: Arc<AuthInvalidation>,
    pub keys: KeyEventAudit,
    pub sink: Arc<AuditEventSink>,
}

impl Effects {
    // the shared audit pipeline's sink and key audit, so member and key rows reach the started service's callbacks
    pub(super) fn build(backend: &Backend<'_>, invalidation: Arc<AuthInvalidation>) -> Self {
        let parts = &backend.state.audit_sink.parts;
        Self {
            invalidation,
            keys: parts.key_audit(),
            sink: Arc::clone(&parts.sink),
        }
    }
}

#[async_trait]
impl MemberBudgetAudit for Effects {
    async fn record(&self, entry: MemberBudgetAuditEntry<'_>) {
        self.sink
            .create_object_audit_log(ObjectAuditLog {
                object_id: entry.team_id,
                action: AuditAction::Updated,
                litellm_changed_by: entry.litellm_changed_by,
                caller: entry.caller,
                litellm_proxy_admin_name: entry.litellm_proxy_admin_name,
                table_name: AuditTable::Team,
                before_value: Some(entry.before_value),
                after_value: Some(entry.after_value),
            })
            .await;
    }
}

#[async_trait]
impl MemberSpendInvalidation for Effects {
    async fn invalidate(&self, user_id: &str, team_id: &str) -> Result<(), InvalidationError> {
        self.invalidation
            .invalidate_team_member_spend(
                &MembershipInflight::<()>::default(),
                user_id,
                team_id,
                None,
            )
            .await
    }
}
