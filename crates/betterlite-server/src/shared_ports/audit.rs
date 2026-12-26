use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_management::ui_theme_routes::ports::{ThemeAudit, ThemeAuditEntry};

use crate::audit_events::enums::{AuditAction, AuditTable};
use crate::audit_events::identity::CallerIdentity;
use crate::audit_events::sink::AuditEventSink;
use crate::config_audit::{ConfigChange, config_audit_log};
use crate::settings_services::ports::{ConfigAudit, ConfigAuditEntry};

// create_config_audit_log: every settings write lands as an "updated" row on the config table, redacted and never failing
pub struct ConfigAuditLog {
    pub sink: Arc<AuditEventSink>,
}

impl ConfigAuditLog {
    async fn record_update(
        &self,
        param: &str,
        before: Option<&JsonValue>,
        after: &JsonValue,
        caller: &CallerIdentity,
    ) {
        let change = ConfigChange {
            param,
            action: AuditAction::Updated,
            table: AuditTable::Config,
            before,
            after: Some(after),
            caller,
        };
        config_audit_log(&self.sink, change).await;
    }
}

#[async_trait]
impl ConfigAudit for ConfigAuditLog {
    async fn record_config_update(&self, entry: ConfigAuditEntry) {
        let setting = entry.setting.as_str();
        let before = entry.before_value.as_ref();
        self.record_update(setting, before, &entry.after_value, &entry.admin)
            .await;
    }
}

// update_ui_theme_settings schedules create_config_audit_log for the ui_theme_config param
#[async_trait]
impl ThemeAudit for ConfigAuditLog {
    async fn record_theme_update(&self, entry: ThemeAuditEntry) {
        let before = entry.before.as_ref();
        self.record_update("ui_theme_config", before, &entry.after, &entry.caller)
            .await;
    }
}
