use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_server_management::ui_theme_routes::ports::{ThemeAudit as _, ThemeAuditEntry};
use secrecy::{ExposeSecret, SecretString};

use super::support::{RecordingRepository, audit_sink, value};
use crate::audit_events::enums::{AuditAction, AuditTable};
use crate::audit_events::identity::CallerIdentity;
use crate::settings_services::keys::SettingKey;
use crate::settings_services::ports::{ConfigAudit as _, ConfigAuditEntry};
use crate::shared_ports::audit::ConfigAuditLog;

#[tokio::test]
async fn audit_records_one_updated_config_entry() {
    let repository = Arc::new(RecordingRepository::default());
    let log = ConfigAuditLog {
        sink: Arc::new(audit_sink(&repository)),
    };
    log.record_config_update(ConfigAuditEntry {
        setting: SettingKey::McpToolSearch,
        before_value: None,
        after_value: value(r#"{"mcp_tool_search": true}"#),
        admin: CallerIdentity {
            user_id: Some("admin-user".to_owned()),
            api_key: Some(SecretString::from("sk-admin".to_owned())),
            metadata: None,
            team_metadata: None,
        },
    })
    .await;
    let records = repository.inserted();
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record.action, AuditAction::Updated);
    assert_eq!(record.table_name, AuditTable::Config);
    assert_eq!(record.object_id, "mcp_tool_search");
    assert_eq!(record.changed_by.as_deref(), Some("admin-user"));
    assert_eq!(
        record
            .changed_by_api_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("sk-admin")
    );
    assert!(record.before_value.is_none());
    let Some(JsonValue::Object(block)) = &record.updated_values else {
        panic!("the stored block is the decoded update");
    };
    assert_eq!(block.get("mcp_tool_search"), Some(&JsonValue::Bool(true)));
}

#[tokio::test]
async fn theme_update_writes_a_config_row() {
    let repository = Arc::new(RecordingRepository::default());
    let log = ConfigAuditLog {
        sink: Arc::new(audit_sink(&repository)),
    };
    log.record_theme_update(ThemeAuditEntry {
        before: Some(value(r#"{"logo_url": null}"#)),
        after: value(r#"{"logo_url": "https://example.com/logo.png"}"#),
        caller: CallerIdentity {
            user_id: Some("admin-user".to_owned()),
            api_key: None,
            metadata: None,
            team_metadata: None,
        },
    })
    .await;
    let records = repository.inserted();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].object_id, "ui_theme_config");
    assert_eq!(records[0].action, AuditAction::Updated);
    assert_eq!(records[0].table_name, AuditTable::Config);
}
