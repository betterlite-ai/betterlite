use super::backend::Backend;
use async_trait::async_trait;
use betterlite_auth::auth_invalidation::{
    AuthInvalidation, error::InvalidationError, registry::MembershipInflight,
};
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_server_base::audit_events::{
    callbacks::{
        AuditCallbackDispatcher, AuditCallbackError, AuditCallbackRegistry, AuditLogCallback,
        AuditTaskSpawner, TrackerSpawner,
    },
    enums::{AuditAction, AuditTable},
    settings::{AuditSettings, ConfiguredAuditSettings},
    sink::{AuditEventSink, ObjectAuditLog, SystemAuditClock},
};
use betterlite_server_management::{
    audit::repository::PostgresAuditLogRepository,
    key_events::audit::{KeyEventAudit, SinkScheduler},
    team_member_budgets::ports::{
        MemberBudgetAudit, MemberBudgetAuditEntry, MemberSpendInvalidation,
    },
};
use std::sync::Arc;
use uuid::Uuid;

pub(super) struct Effects {
    pub invalidation: Arc<AuthInvalidation>,
    pub keys: KeyEventAudit,
    pub sink: Arc<AuditEventSink>,
}

impl Effects {
    pub(super) fn build(backend: &Backend<'_>, invalidation: Arc<AuthInvalidation>) -> Self {
        let settings: Arc<dyn AuditSettings> = Arc::new(ConfiguredAuditSettings {
            config: backend.state.config.sections.audit_events.clone(),
            callbacks: Vec::new(),
        });
        let spawner: Arc<dyn AuditTaskSpawner> = Arc::new(TrackerSpawner {
            tasks: backend.tasks.clone(),
        });
        let sink = Arc::new(AuditEventSink {
            settings: Arc::clone(&settings),
            callbacks: Arc::new(AuditCallbackDispatcher::new(
                Arc::new(Unconfigured),
                Arc::clone(&spawner),
            )),
            repository: Arc::new(PostgresAuditLogRepository {
                store: backend.stores.writer.as_ref().clone(),
            }),
            clock: Arc::new(SystemAuditClock),
            new_id: Arc::new(|| Uuid::new_v4().to_string()),
        });
        let keys = KeyEventAudit {
            settings,
            clock: Arc::new(SystemAuditClock),
            new_id: Arc::clone(&sink.new_id),
            scheduler: Arc::new(SinkScheduler {
                sink: Arc::clone(&sink),
                spawner,
            }),
            litellm_proxy_admin_name: Some(LITELLM_PROXY_ADMIN_NAME.to_owned()),
        };
        Self {
            invalidation,
            keys,
            sink,
        }
    }
}

pub(super) struct Unconfigured;
impl AuditCallbackRegistry for Unconfigured {
    fn resolve(&self, _name: &str) -> Option<Arc<dyn AuditLogCallback>> {
        None
    }
    fn build_dedicated_s3_logger(
        &self,
        _params: &JsonValue,
    ) -> Result<Arc<dyn AuditLogCallback>, AuditCallbackError> {
        Err(AuditCallbackError::Failed)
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
