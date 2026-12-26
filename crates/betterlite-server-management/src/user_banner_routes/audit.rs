use super::{error::BannerError, model::Banner};
use crate::{audit::service::AuditSubmission, config_override_support::audit::ConfigOverrideAudit};
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::auxiliary_repository::user_banner::USER_BANNER_ROW_ID;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_redact::setting_redaction::dump_redacted_config;
use betterlite_server_base::audit_events::{
    enums::{AuditAction, AuditTable},
    identity::{CallerIdentity, get_audit_log_changed_by},
    record::AuditLogRecord,
};

pub(super) fn submit(
    audit: &dyn ConfigOverrideAudit,
    caller: &CallerIdentity,
    before: &Banner,
    after: &Banner,
) -> Result<(), BannerError> {
    let before_value = serde_json::to_value(before)?;
    let after_value = serde_json::to_value(after)?;
    let record = AuditLogRecord {
        id: audit.new_record_id(),
        updated_at: audit.record_time(),
        changed_by: get_audit_log_changed_by(None, caller, Some(LITELLM_PROXY_ADMIN_NAME)),
        changed_by_api_key: caller.api_key.clone(),
        action: AuditAction::Updated,
        table_name: AuditTable::UiSettings,
        object_id: USER_BANNER_ROW_ID.to_owned(),
        before_value: dump_redacted_config(Some(&before_value), false).map(JsonValue::String),
        updated_values: dump_redacted_config(Some(&after_value), false).map(JsonValue::String),
    };
    if let AuditSubmission::Rejected(reason) = audit.submit(record) {
        tracing::warn!(?reason, "saved banner audit was rejected");
    }
    Ok(())
}
