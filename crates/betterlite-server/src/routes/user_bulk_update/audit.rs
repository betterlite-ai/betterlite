use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_base::audit_events::callbacks::{
    AuditCallbackDispatcher, AuditCallbackError, AuditCallbackRegistry, AuditLogCallback,
    AuditTaskSpawner,
};
use betterlite_server_base::audit_events::settings::ConfiguredAuditSettings;
use betterlite_server_base::audit_events::sink::{AuditEventSink, SystemAuditClock};
use betterlite_server_management::audit::repository::PostgresAuditLogRepository;
use uuid::Uuid;

use crate::state::ServerState;
use betterlite_config::sections::audit_events::Settings;
use betterlite_server_management::user_bulk_update::error::BulkError;

struct CallbackRegistry;

#[cfg_attr(test, mutants::skip)]
impl AuditCallbackRegistry for CallbackRegistry {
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

#[cfg_attr(test, mutants::skip)]
pub(super) fn audit_sink(
    database: &Arc<PostgresStore>,
    server: &Arc<ServerState>,
    spawner: Arc<dyn AuditTaskSpawner>,
) -> Arc<AuditEventSink> {
    let repository = Arc::new(PostgresAuditLogRepository {
        store: database.as_ref().clone(),
    });
    let callbacks = Arc::new(AuditCallbackDispatcher::new(
        Arc::new(CallbackRegistry),
        spawner,
    ));
    Arc::new(AuditEventSink {
        repository,
        callbacks,
        settings: Arc::new(ConfiguredAuditSettings {
            config: server.config.sections.audit_events.clone(),
            callbacks: Vec::new(),
        }),
        new_id: Arc::new(|| Uuid::new_v4().to_string()),
        clock: Arc::new(SystemAuditClock),
    })
}

pub(super) fn check_callbacks(settings: &Settings) -> Result<(), BulkError> {
    if settings.is_audit_logging_enabled(None) && !settings.audit_log_callbacks.is_empty() {
        return Err(BulkError::HttpError {
            status: 500,
            message: format!(
                "audit_log_callbacks cannot be delivered by this route: {}",
                settings.audit_log_callbacks.join(", ")
            ),
        });
    }
    Ok(())
}

mod tests;
