use std::sync::Arc;

use async_trait::async_trait;

use crate::audit_events::enums::{AuditAction, AuditTable};
use crate::audit_events::sink::AuditEventSink;
use crate::config_audit::{ConfigChange, config_audit_log};
use crate::settings_services::ports::{ConfigAudit, ConfigAuditEntry};

// create_config_audit_log: every settings write lands as an "updated" row on the config table, redacted and never failing
pub struct ConfigAuditLog {
    pub sink: Arc<AuditEventSink>,
}

impl ConfigAuditLog {
    pub fn new(sink: Arc<AuditEventSink>) -> Self {
        Self { sink }
    }
}

#[async_trait]
impl ConfigAudit for ConfigAuditLog {
    async fn record_config_update(&self, entry: ConfigAuditEntry) {
        config_audit_log(
            &self.sink,
            ConfigChange {
                param: entry.setting.as_str(),
                action: AuditAction::Updated,
                table: AuditTable::Config,
                before: entry.before_value.as_ref(),
                after: Some(&entry.after_value),
                caller: &entry.admin,
            },
        )
        .await;
    }
}
