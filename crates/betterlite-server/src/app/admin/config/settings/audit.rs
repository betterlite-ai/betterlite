use std::sync::Arc;

use betterlite_config::ui_settings::UiSettingsDict;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_management::allowed_ip_routes::audit::ConfigAudit;
use betterlite_server_management::audit::service::AuditSubmission;
use betterlite_server_management::config_override_support::audit::ConfigOverrideAudit;
use betterlite_server_management::ui_settings_routes::{
    audit::ServiceUiSettingsAudit, ports::UiSettingsAudit,
};
use betterlite_server_ops::coordination_redis_routes::audit::{
    AuditAdmission, CoordinationRedisAudit, CoordinationRedisAuditEntry,
    QueuedCoordinationRedisAudit,
};
use chrono::{DateTime, FixedOffset};

use crate::state::audit_sink::Parts;

// In-memory servers without an audit worker still need the pipeline's IDs and clock.
impl ConfigOverrideAudit for Parts {
    fn new_record_id(&self) -> String {
        self.service
            .get()
            .map_or_else(|| (self.new_id)(), |service| (service.new_id)())
    }

    fn record_time(&self) -> DateTime<FixedOffset> {
        self.service
            .get()
            .map_or_else(|| self.clock.now(), |service| service.clock.now())
    }

    fn submit(&self, record: AuditLogRecord) -> AuditSubmission {
        self.service
            .get()
            .map_or(AuditSubmission::Disabled, |service| {
                service.try_submit(record)
            })
    }
}

impl ConfigAudit for Parts {
    fn new_record_id(&self) -> String {
        ConfigOverrideAudit::new_record_id(self)
    }

    fn record_time(&self) -> DateTime<FixedOffset> {
        ConfigOverrideAudit::record_time(self)
    }

    fn submit(&self, record: AuditLogRecord) -> AuditSubmission {
        ConfigOverrideAudit::submit(self, record)
    }
}

impl UiSettingsAudit for Parts {
    fn schedule_patch(
        &self,
        before: &UiSettingsDict,
        after: &UiSettingsDict,
        caller: &CallerIdentity,
    ) {
        if let Some(service) = self.service.get() {
            ServiceUiSettingsAudit {
                service: Arc::clone(service),
                spawner: Arc::clone(&self.spawner),
            }
            .schedule_patch(before, after, caller);
        }
    }
}

impl CoordinationRedisAudit for Parts {
    fn enabled(&self) -> bool {
        self.service
            .get()
            .is_some_and(|service| service.settings.config.is_audit_logging_enabled(None))
    }

    fn submit(&self, entry: CoordinationRedisAuditEntry) -> AuditAdmission {
        let Some(service) = self.service.get() else {
            return AuditAdmission::Disabled;
        };
        QueuedCoordinationRedisAudit {
            service: Arc::clone(service),
        }
        .submit(entry)
    }
}
