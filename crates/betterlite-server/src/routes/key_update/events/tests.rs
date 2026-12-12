#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::audit_events::Settings as AuditConfig;
use betterlite_config::sections::key_event_sinks::Settings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_server_base::audit_events::enums::AuditAction;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::audit_events::settings::ConfiguredAuditSettings;
use betterlite_server_base::audit_events::sink::SystemAuditClock;
use betterlite_server_base::key_fields::decode::decode_key_request;
use betterlite_server_base::key_fields::update::UpdateKeyRequest;
use betterlite_server_management::key_events::audit::{KeyAuditScheduler, KeyEventAudit};
use betterlite_server_management::key_events::types::{KeyEventCaller, UpdatedEvent};
use betterlite_server_management::key_patch_fields::Row;
use betterlite_server_management::key_update_write::effects::{
    SupervisedUpdateEvents, UpdateEvents as _, UpdatedDelivery,
};
use tokio_util::task::TaskTracker;

use super::{NoSecretManager, UpdatedEventDispatch, configured, updated};
use crate::routes::tests::state_for;
use crate::state::audit_sink::Slot as AuditSinkSlot;
use betterlite_secret_managers::secret_contracts::BaseSecretManager as _;
use betterlite_secret_managers::secret_contracts::options::{
    DeleteOptions, SecretOptions, SecretWrite,
};
use secrecy::SecretString;

fn event(response: Option<&Row>) -> UpdatedEvent {
    let decoded = decode_key_request(br#"{"key":"sk-event","key_alias":"new"}"#).unwrap();
    updated(
        UpdateKeyRequest::read(&decoded).unwrap(),
        serde_json::from_str(r#"{"token":"stored-hash","key_alias":"old"}"#).unwrap(),
        response,
    )
}

#[test]
fn event_preserves_response_and_resolved_key() {
    let response = Row::from([(
        String::from("key_alias"),
        JsonData::String(String::from("new")),
    )]);
    let built = event(Some(&response));
    assert_eq!(
        built.response,
        JsonData::Object(Row::from([
            (
                String::from("token"),
                JsonData::String(hash_token("sk-event"))
            ),
            (String::from("data"), JsonData::Object(response)),
        ]))
    );
    assert_eq!(built.row.key_alias.as_deref(), Some("old"));
    let request = built.data.project().unwrap().supplied;
    assert_eq!(
        request.get("key_alias"),
        Some(&JsonData::String(String::from("new")))
    );
    assert_eq!(
        request.get("key"),
        Some(&JsonData::String(String::from("sk-event")))
    );
}

#[test]
fn event_preserves_missing_response() {
    let built = event(None);
    assert_eq!(built.response, JsonData::Null);
    assert_eq!(built.row.key_alias.as_deref(), Some("old"));
}

#[derive(Default)]
struct Records(Mutex<Vec<AuditLogRecord>>);

impl KeyAuditScheduler for Records {
    fn schedule(&self, record: AuditLogRecord) {
        self.0.lock().unwrap().push(record);
    }
}

#[tokio::test]
async fn tracked_event_dispatches_updated_audit() {
    let records = Arc::new(Records::default());
    let delivery = dispatcher(&records);
    let tasks = TaskTracker::new();
    let events = SupervisedUpdateEvents {
        tasks: &tasks,
        delivery,
    };
    events.schedule(
        event(None),
        KeyEventCaller {
            identity: CallerIdentity {
                user_id: Some(String::from("owner")),
                api_key: None,
                metadata: Some(
                    serde_json::from_str(r#"{"allow_litellm_changed_by_header":true}"#).unwrap(),
                ),
                team_metadata: None,
            },
            token: None,
        },
        Some("auditor"),
    );
    tasks.close();
    tasks.wait().await;
    let saved = records.0.lock().unwrap().clone();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].action, AuditAction::Updated);
    assert_eq!(saved[0].object_id, hash_token("sk-event"));
    assert_eq!(saved[0].changed_by.as_deref(), Some("auditor"));
    assert!(saved[0].before_value.is_some());
    assert!(saved[0].updated_values.is_some());
}

#[test]
fn configured_event_settings() {
    let config = ConfigLoader { lookup: BTreeMap::<String, String>::new() }
        .load("general_settings:\n  key_management_settings:\n    store_virtual_keys: true\n    prefix_for_stored_virtual_keys: custom/\nlitellm_settings:\n  store_audit_logs: false\n")
        .unwrap();
    let state = state_for(&config);
    let delivery = configured(&state);
    assert!(delivery.settings.store_virtual_keys);
    assert_eq!(delivery.settings.prefix_for_stored_virtual_keys, "custom/");
    assert!(!delivery.audit.settings.is_audit_logging_enabled(None));
    let parts = AuditSinkSlot::parts(&state);
    assert!(Arc::ptr_eq(&delivery.audit.settings, &parts.settings));
    assert!(Arc::ptr_eq(&delivery.audit.scheduler, &parts.scheduler));
}

fn dispatcher(records: &Arc<Records>) -> Arc<dyn UpdatedDelivery> {
    Arc::new(UpdatedEventDispatch {
        audit: KeyEventAudit {
            settings: Arc::new(ConfiguredAuditSettings {
                config: AuditConfig::default(),
                callbacks: Vec::new(),
            }),
            clock: Arc::new(SystemAuditClock),
            new_id: Arc::new(|| String::from("event-audit")),
            scheduler: Arc::<Records>::clone(records),
            litellm_proxy_admin_name: Some(String::from("admin")),
        },
        settings: Settings::default(),
    })
}

#[tokio::test]
async fn absent_secret_manager_has_no_value() {
    let manager = NoSecretManager;
    assert!(
        manager
            .sync_read_secret("key", SecretOptions::default())
            .unwrap()
            .is_none()
    );
    assert!(
        manager
            .async_read_secret("key", SecretOptions::default())
            .await
            .unwrap()
            .is_none()
    );
    let secret = SecretString::from("sk-event");
    manager
        .async_write_secret(SecretWrite {
            secret_name: "key",
            secret_value: &secret,
            description: None,
            options: SecretOptions::default(),
            tags: None,
        })
        .await
        .unwrap();
    manager
        .async_delete_secret("key", DeleteOptions::default())
        .await
        .unwrap();
}
