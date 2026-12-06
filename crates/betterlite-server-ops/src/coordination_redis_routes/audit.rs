use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::audit_events::sink::AuditClock as _;
use betterlite_server_management::audit::service::{AuditService, AuditSubmission};
use chrono::{DateTime, FixedOffset};
use secrecy::SecretString;
use serde::Deserialize;

pub const COORDINATION_REDIS_OBJECT_ID: &str = "coordination_redis";

// What LiteLLM's LiteLLM_AuditLogs row carries, with the before and after blocks already masked.
#[derive(Debug)]
pub struct CoordinationRedisAuditEntry {
    pub action: AuditAction,
    pub litellm_changed_by: Option<String>,
    pub user_id: Option<String>,
    pub api_key: Option<SecretString>,
    pub before_value: String,
    pub updated_values: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuditAdmission {
    Disabled,
    Accepted,
    Rejected,
}

// B065's owned queue is the production side; tests and the oracle record the entry instead.
pub trait CoordinationRedisAudit: Send + Sync {
    fn enabled(&self) -> bool;

    fn submit(&self, entry: CoordinationRedisAuditEntry) -> AuditAdmission;
}

pub struct QueuedCoordinationRedisAudit {
    pub service: Arc<AuditService>,
}

impl CoordinationRedisAudit for QueuedCoordinationRedisAudit {
    // the setting needs a live audit service; every route test fakes CoordinationRedisAudit
    #[cfg_attr(test, mutants::skip)]
    fn enabled(&self) -> bool {
        self.service.settings.config.is_audit_logging_enabled(None)
    }

    fn submit(&self, entry: CoordinationRedisAuditEntry) -> AuditAdmission {
        let id = (self.service.new_id.as_ref())();
        let record = pending_record(&entry, self.service.clock.now(), id);
        admission(self.service.try_submit(record))
    }
}

// The source logs the audit through its own task and never waits; B065's queue admission reports the drop.
fn admission(submission: AuditSubmission) -> AuditAdmission {
    match submission {
        AuditSubmission::Disabled => AuditAdmission::Disabled,
        AuditSubmission::Accepted => AuditAdmission::Accepted,
        AuditSubmission::Rejected(_) => AuditAdmission::Rejected,
    }
}

// `litellm_changed_by or user_id or litellm_proxy_admin_name`, with no metadata opt-in for this route.
pub fn pending_record(
    entry: &CoordinationRedisAuditEntry,
    now: DateTime<FixedOffset>,
    id: String,
) -> AuditLogRecord {
    AuditLogRecord {
        id,
        updated_at: now,
        changed_by: Some(changed_by(
            entry.litellm_changed_by.as_deref(),
            entry.user_id.as_deref(),
        )),
        changed_by_api_key: entry.api_key.clone(),
        action: entry.action,
        table_name: AuditTable::Config,
        object_id: COORDINATION_REDIS_OBJECT_ID.to_owned(),
        before_value: Some(JsonValue::String(entry.before_value.clone())),
        updated_values: Some(JsonValue::String(entry.updated_values.clone())),
    }
}

fn changed_by(litellm_changed_by: Option<&str>, user_id: Option<&str>) -> String {
    let header = litellm_changed_by.filter(|value| !value.is_empty());
    let user = user_id.filter(|value| !value.is_empty());
    header
        .or(user)
        .map_or_else(|| LITELLM_PROXY_ADMIN_NAME.to_owned(), str::to_owned)
}

// The caller's key carries the user id and the stored (hashed) api key, as user_api_key_dict does.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct AuditCallerKey {
    pub user_id: Option<String>,
    pub api_key: Option<SecretString>,
}
