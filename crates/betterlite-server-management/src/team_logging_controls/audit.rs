use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::audit_events::Settings;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_server_base::audit_events::callbacks::{AuditTaskSpawner, TrackerSpawner};
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::audit_events::settings::ConfiguredAuditSettings;
use betterlite_server_base::audit_events::sink::{
    AuditClock, AuditLogRepository as _, AuditRepositoryError, SystemAuditClock,
};
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use crate::audit::repository::PostgresAuditLogRepository;
use crate::team_callback_policy::audit::{TeamAuditWriter, TeamCallbackAudit};

// LiteLLM's audit table row for a team-callback change, written through the shared Postgres repository
#[async_trait]
impl TeamAuditWriter for PostgresAuditLogRepository {
    async fn write(&self, record: AuditLogRecord) -> Result<(), AuditRepositoryError> {
        self.insert_audit_log(&record).await?;
        Ok(())
    }
}

// _emit_team_callback_audit_log's dependencies, with the row writer the MIT fallback would use in its premium branch
pub fn postgres_team_callback_audit(
    settings: Settings,
    store: PostgresStore,
    tasks: TaskTracker,
) -> TeamCallbackAudit {
    TeamCallbackAudit {
        settings: Arc::new(ConfiguredAuditSettings {
            config: settings,
            callbacks: Vec::new(),
        }),
        clock: Arc::new(SystemAuditClock),
        new_id: Arc::new(|| Uuid::new_v4().to_string()),
        writer: Arc::new(PostgresAuditLogRepository { store }),
        spawner: Arc::new(TrackerSpawner { tasks }),
        litellm_proxy_admin_name: Some(LITELLM_PROXY_ADMIN_NAME.to_owned()),
    }
}
