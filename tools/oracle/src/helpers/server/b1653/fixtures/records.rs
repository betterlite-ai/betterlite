use std::sync::{Mutex, PoisonError};

use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_ops::coordination_redis_routes::audit::{
    AuditAdmission, CoordinationRedisAudit, CoordinationRedisAuditEntry, pending_record,
};
use chrono::DateTime;
use secrecy::ExposeSecret as _;
use serde_json::{Value, json};

const AUDIT_ID: &str = "oracle-audit";
const AUDIT_SECONDS: i64 = 1_767_323_045; // 2026-01-02T03:04:05Z, fixed so the compared row never carries the wall clock

pub(crate) struct RecordingAudit {
    pub(crate) enabled: bool,
    pub(crate) records: Mutex<Vec<AuditLogRecord>>,
}

impl CoordinationRedisAudit for RecordingAudit {
    fn enabled(&self) -> bool {
        self.enabled
    }

    fn submit(&self, entry: CoordinationRedisAuditEntry) -> AuditAdmission {
        let now = DateTime::from_timestamp(AUDIT_SECONDS, 0)
            .unwrap_or_default()
            .fixed_offset();
        let record = pending_record(&entry, now, AUDIT_ID.to_owned());
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(record);
        AuditAdmission::Accepted
    }
}

pub(crate) fn audit_rows(records: &[AuditLogRecord]) -> Value {
    Value::Array(records.iter().map(audit_row).collect())
}

fn audit_row(record: &AuditLogRecord) -> Value {
    let api_key = record
        .changed_by_api_key
        .as_ref()
        .map(|key| key.expose_secret().to_owned());
    json!({
        "action": record.action.as_str(),
        "changed_by": record.changed_by,
        "changed_by_api_key": api_key,
        "table_name": record.table_name.as_str(),
        "object_id": record.object_id,
        "updated_values": parsed_text(record.updated_values.as_ref()),
        "before_value": parsed_text(record.before_value.as_ref()),
    })
}

fn parsed_text(text: Option<&Value>) -> Value {
    let Some(Value::String(json_text)) = text else {
        return Value::Null;
    };
    serde_json::from_str::<Value>(json_text).unwrap_or(Value::Null)
}
