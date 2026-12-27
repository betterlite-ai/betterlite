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

// In-memory servers can start without an audit worker. Keep the pipeline's IDs and clock
// available in that case, and let the normal service make its own admission decision.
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

pub(super) struct SettingsAudit {
    ui: Option<ServiceUiSettingsAudit>,
    redis: Option<QueuedCoordinationRedisAudit>,
}

impl From<&Parts> for SettingsAudit {
    fn from(parts: &Parts) -> Self {
        let started = parts.service.get();
        Self {
            ui: started.map(|service| ServiceUiSettingsAudit {
                service: Arc::clone(service),
                spawner: Arc::clone(&parts.spawner),
            }),
            redis: started.map(|service| QueuedCoordinationRedisAudit {
                service: Arc::clone(service),
            }),
        }
    }
}

impl UiSettingsAudit for SettingsAudit {
    fn schedule_patch(
        &self,
        before: &UiSettingsDict,
        after: &UiSettingsDict,
        caller: &CallerIdentity,
    ) {
        if let Some(ui) = &self.ui {
            ui.schedule_patch(before, after, caller);
        }
    }
}

impl CoordinationRedisAudit for SettingsAudit {
    fn enabled(&self) -> bool {
        self.redis
            .as_ref()
            .is_some_and(CoordinationRedisAudit::enabled)
    }

    fn submit(&self, entry: CoordinationRedisAuditEntry) -> AuditAdmission {
        self.redis
            .as_ref()
            .map_or(AuditAdmission::Disabled, |redis| redis.submit(entry))
    }
}
