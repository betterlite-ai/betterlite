mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_server_base::audit_events::callbacks::{
    AuditCallbackConfig, AuditCallbackDispatcher, AuditCallbackError, AuditCallbackRegistry,
    AuditLogCallback, AuditTaskSpawner, TrackerSpawner,
};
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::audit_events::settings::{AuditSettings, ConfiguredAuditSettings};
use betterlite_server_base::audit_events::sink::{
    AuditEventSink, ObjectAuditLog, SystemAuditClock,
};
use betterlite_server_base::key_fields::decode::to_object;
use betterlite_server_management::audit::repository::PostgresAuditLogRepository;
use betterlite_server_management::key_events::audit::{KeyEventAudit, SinkScheduler};
use betterlite_server_management::user_bulk_create::audit::{AuditError, CreationAudit};
use betterlite_server_management::user_bulk_create::ports::AuditRow;
use betterlite_server_management::user_bulk_delete::audit::{
    UserAuditFailure, UserDeletionAudit, user_row_dump,
};
use tokio_util::task::TaskTracker;

use super::Backend;

pub(super) struct Audits {
    pub users: Users,
    pub keys: KeyEventAudit,
}

pub(super) struct Users(Arc<AuditEventSink>);

pub(super) fn build(backend: &Backend, tasks: &TaskTracker) -> Audits {
    let settings: Arc<dyn AuditSettings> = Arc::new(ConfiguredAuditSettings {
        config: backend.server.config.sections.audit_events.clone(),
        callbacks: backend
            .server
            .config
            .sections
            .audit_events
            .audit_log_callbacks
            .iter()
            .cloned()
            .map(AuditCallbackConfig::Named)
            .collect(),
    });
    let spawner: Arc<dyn AuditTaskSpawner> = Arc::new(TrackerSpawner {
        tasks: tasks.clone(),
    });
    let new_id = backend.dependencies.new_id;
    let sink = Arc::new(AuditEventSink {
        settings: Arc::clone(&settings),
        callbacks: Arc::new(AuditCallbackDispatcher::new(
            Arc::new(Unconfigured),
            Arc::clone(&spawner),
        )),
        repository: Arc::new(PostgresAuditLogRepository {
            store: backend.store.as_ref().clone(),
        }),
        clock: Arc::new(SystemAuditClock),
        new_id: Arc::new(move || new_id().to_string()),
    });
    Audits {
        keys: KeyEventAudit {
            settings,
            clock: Arc::new(SystemAuditClock),
            new_id: Arc::new(move || new_id().to_string()),
            scheduler: Arc::new(SinkScheduler {
                sink: Arc::clone(&sink),
                spawner,
            }),
            litellm_proxy_admin_name: Some(LITELLM_PROXY_ADMIN_NAME.to_owned()),
        },
        users: Users(sink),
    }
}

// Bulk create and delete refuse configured callbacks before this sink is built, so this registry only serves audit-disabled requests.
struct Unconfigured;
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
