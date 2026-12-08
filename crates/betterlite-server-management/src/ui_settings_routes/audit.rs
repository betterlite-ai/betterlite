use std::sync::Arc;

use betterlite_config::sections::settings::settings_rules::JsonValue;
use betterlite_config::ui_settings::UiSettingsDict;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_redact::setting_redaction::dump_redacted_config;
use betterlite_server_base::audit_events::callbacks::{AuditCallbackFuture, AuditTaskSpawner};
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::audit_events::sink::ObjectAuditLog;

use crate::audit::service::AuditService;

use super::ports::UiSettingsAudit;

const UI_SETTINGS_AUDIT_OBJECT_ID: &str = "ui_settings";

// create_config_audit_log(param_name="ui_settings", action="updated", table_name=UI_SETTINGS_TABLE_NAME), scheduled on B065.
pub struct ServiceUiSettingsAudit {
    pub service: Arc<AuditService>,
    pub spawner: Arc<dyn AuditTaskSpawner>,
}

impl UiSettingsAudit for ServiceUiSettingsAudit {
    fn schedule_patch(
        &self,
        before: &UiSettingsDict,
        after: &UiSettingsDict,
        caller: &CallerIdentity,
    ) {
        if !self.service.settings.config.is_audit_logging_enabled(None) {
            return;
        }
        let before_value = dump_redacted_config(Some(&settings_payload(before)), false);
        let after_value = dump_redacted_config(Some(&settings_payload(after)), false);
        let service = Arc::clone(&self.service);
        let identity = caller.clone();
        let task: AuditCallbackFuture = Box::pin(async move {
            service
                .create_object_audit_log(ObjectAuditLog {
                    object_id: UI_SETTINGS_AUDIT_OBJECT_ID,
                    action: AuditAction::Updated,
                    litellm_changed_by: None,
                    caller: &identity,
                    litellm_proxy_admin_name: Some(LITELLM_PROXY_ADMIN_NAME),
                    table_name: AuditTable::UiSettings,
                    before_value: before_value.as_deref(),
                    after_value: after_value.as_deref(),
                })
                .await;
        });
        self.spawner.spawn(task);
    }
}

fn settings_payload(settings: &UiSettingsDict) -> JsonValue {
    JsonValue::Object(
        settings
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    )
}
