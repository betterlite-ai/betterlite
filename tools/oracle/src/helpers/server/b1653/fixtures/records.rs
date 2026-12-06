use std::sync::{Mutex, PoisonError};

use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_server_base::audit_events::enums::AuditTable;
use betterlite_server_ops::coordination_redis_routes::audit::{
    AuditAdmission, COORDINATION_REDIS_OBJECT_ID, CoordinationRedisAudit,
    CoordinationRedisAuditEntry,
};
use secrecy::ExposeSecret as _;
use serde_json::{Value, json};

pub(crate) struct RecordingAudit {
    pub(crate) enabled: bool,
    pub(crate) entries: Mutex<Vec<CoordinationRedisAuditEntry>>,
}

impl CoordinationRedisAudit for RecordingAudit {
    fn enabled(&self) -> bool {
        self.enabled
    }

    fn submit(&self, entry: CoordinationRedisAuditEntry) -> AuditAdmission {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(entry);
        AuditAdmission::Accepted
    }
}

pub(crate) fn audit_rows(entries: &[CoordinationRedisAuditEntry]) -> Value {
    let mut rows = Vec::with_capacity(entries.len());
    for entry in entries {
        rows.push(audit_row(entry));
    }
    Value::Array(rows)
}

fn audit_row(entry: &CoordinationRedisAuditEntry) -> Value {
    let header = entry
        .litellm_changed_by
        .as_ref()
        .filter(|value| !value.is_empty());
    let user = entry.user_id.as_ref().filter(|value| !value.is_empty());
    let changed_by = match header.or(user) {
        Some(value) => value.clone(),
        None => LITELLM_PROXY_ADMIN_NAME.to_owned(),
    };
    let api_key = entry
        .api_key
        .as_ref()
        .map(|key| key.expose_secret().to_owned());
    json!({
        "action": entry.action.as_str(),
        "changed_by": changed_by,
        "changed_by_api_key": api_key,
        "table_name": AuditTable::Config.as_str(),
        "object_id": COORDINATION_REDIS_OBJECT_ID,
        "updated_values": parsed_text(&entry.updated_values),
        "before_value": parsed_text(&entry.before_value),
    })
}

fn parsed_text(text: &str) -> Value {
    serde_json::from_str::<Value>(text).unwrap_or(Value::Null)
}
