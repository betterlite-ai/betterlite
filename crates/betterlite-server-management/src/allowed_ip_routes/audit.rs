use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::setting_redaction::dump_redacted_config;
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use betterlite_server_base::audit_events::identity::{CallerIdentity, get_audit_log_changed_by};
use betterlite_server_base::audit_events::record::AuditLogRecord;
use chrono::{DateTime, FixedOffset};

use crate::audit::service::{AuditService, AuditSubmission};

use super::{ALLOWED_IPS, GENERAL_SETTINGS};

pub trait ConfigAudit: Send + Sync {
    fn new_record_id(&self) -> String;

    fn record_time(&self) -> DateTime<FixedOffset>;

    fn submit(&self, record: AuditLogRecord) -> AuditSubmission;
}

impl ConfigAudit for AuditService {
    // starting the audit worker needs the audit module's own test harness, which this module cannot reach; these adapters only forward
    #[cfg_attr(test, mutants::skip)]
    fn new_record_id(&self) -> String {
        (self.new_id)()
    }

    #[cfg_attr(test, mutants::skip)]
    fn record_time(&self) -> DateTime<FixedOffset> {
        self.clock.now()
    }

    #[cfg_attr(test, mutants::skip)]
    fn submit(&self, record: AuditLogRecord) -> AuditSubmission {
        self.try_submit(record)
    }
}

pub struct AllowedIpAudit<'entry> {
    pub action: AuditAction,
    pub before: &'entry [JsonValue],
    pub after: &'entry [JsonValue],
    pub caller: &'entry CallerIdentity,
}

// proxy_server.py's create_config_audit_log with param general_settings and the allowed_ips block on each side
pub fn submit_allowed_ip_audit(audit: &dyn ConfigAudit, entry: &AllowedIpAudit<'_>) {
    let before = allowed_ips_block(entry.before);
    let after = allowed_ips_block(entry.after);
    let record = AuditLogRecord {
        id: audit.new_record_id(),
        updated_at: audit.record_time(),
        changed_by: get_audit_log_changed_by(None, entry.caller, Some(LITELLM_PROXY_ADMIN_NAME)),
        changed_by_api_key: entry.caller.api_key.clone(),
        action: entry.action,
        table_name: AuditTable::Config,
        object_id: GENERAL_SETTINGS.to_owned(),
        before_value: dump_redacted_config(Some(&before), false).map(JsonValue::String),
        updated_values: dump_redacted_config(Some(&after), false).map(JsonValue::String),
    };
    match AuditLogRecord::masked(record) {
        Ok(masked) => {
            if matches!(audit.submit(masked), AuditSubmission::Rejected(_)) {
                tracing::warn!("Failed to write allowed IP audit log");
            }
        }
        Err(error) => tracing::error!("Failed Creating audit log {error}"),
    }
}

fn allowed_ips_block(ips: &[JsonValue]) -> JsonValue {
    let mut block = JsonMap::new();
    block.insert(ALLOWED_IPS.to_owned(), JsonValue::Array(ips.to_vec()));
    JsonValue::Object(block)
}
