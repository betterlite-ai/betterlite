#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::resolved_key::factories::{SystemPrincipal, system_principal};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::audit_events::Settings as AuditConfig;
use betterlite_config::sections::key_event_sinks::Settings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_logging::budget_email::event::{WebhookEvent, WebhookEventType};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::structured::SensitiveDataMasker;
use betterlite_server_base::audit_events::enums::AuditAction;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::audit_events::settings::ConfiguredAuditSettings;
use betterlite_server_base::audit_events::sink::SystemAuditClock;
use betterlite_server_base::key_fields::decode::{TypedValue, decode_key_request};
use betterlite_server_base::key_fields::request::GenerateKeyRequest;
use betterlite_server_base::key_fields::response::GenerateKeyResponse;
use betterlite_server_base::key_fields::update::UpdateKeyRequest;
use betterlite_server_management::key_create_caller::CreateCaller;
use betterlite_server_management::key_delete::caller::DeleteCaller;
use betterlite_server_management::key_event_sinks::ports::KeyCreatedMailer;
use betterlite_server_management::key_events::audit::{KeyAuditScheduler, KeyEventAudit};
use betterlite_server_management::key_events::encode::{response_dump, row_dump};
use betterlite_server_management::key_events::types::{
    GeneratedEvent, KeyEventCaller, RotatedEvent, UpdatedEvent,
};
use betterlite_server_management::key_patch_fields::Row;
use betterlite_server_management::key_rotation::INTERNAL_JOBS_SERVICE_ACCOUNT;
use betterlite_server_management::key_rotation_write::effects::RotatedDelivery;
use betterlite_server_management::key_update_write::effects::{
    SupervisedUpdateEvents, UpdateEvents as _, UpdatedDelivery,
};
use betterlite_server_management::ui_session_cleanup::ports::{
    DeletedKeyHook as _, DeletedKeyHookCall,
};
use tokio_util::task::TaskTracker;

use super::{KeyEventDispatch, NoSecretManager, configured, updated};
use crate::key_create::effects::GeneratedDelivery;
use crate::proxy_request_contracts::key::KeyRequest;
use crate::routes::tests::state_for;
use crate::state::audit_sink::Slot as AuditSinkSlot;
use betterlite_secret_managers::secret_contracts::BaseSecretManager as _;
use betterlite_secret_managers::secret_contracts::options::{
    DeleteOptions, SecretOptions, SecretWrite,
};
use secrecy::{ExposeSecret, SecretString};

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
    let delivery: Arc<dyn UpdatedDelivery> = dispatcher(&records, true);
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

fn dispatcher(records: &Arc<Records>, store_audit_logs: bool) -> Arc<KeyEventDispatch> {
    let mailer: Arc<dyn KeyCreatedMailer> = Arc::new(SilentMailer);
    dispatcher_with(
        records,
        store_audit_logs,
        Vec::new(),
        mailer,
        Arc::new(Mutex::new(TaskTracker::new())),
    )
}

fn dispatcher_with(
    records: &Arc<Records>,
    store_audit_logs: bool,
    alerting: Vec<String>,
    mailer: Arc<dyn KeyCreatedMailer>,
    tasks: Arc<Mutex<TaskTracker>>,
) -> Arc<KeyEventDispatch> {
    Arc::new(KeyEventDispatch {
        audit: KeyEventAudit {
            settings: Arc::new(ConfiguredAuditSettings {
                config: AuditConfig {
                    store_audit_logs: Some(store_audit_logs),
                    store_audit_logs_env: None,
                    audit_log_callbacks: Vec::new(),
                    s3_audit_callback_params: None,
                },
                callbacks: Vec::new(),
            }),
            clock: Arc::new(SystemAuditClock),
            new_id: Arc::new(|| String::from("event-audit")),
            scheduler: Arc::<Records>::clone(records),
            litellm_proxy_admin_name: Some(String::from("admin")),
        },
        settings: Settings::default(),
        alerting,
        mailer,
        tasks,
    })
}

struct SilentMailer;

#[async_trait]
impl KeyCreatedMailer for SilentMailer {
    async fn send(&self, _event: WebhookEvent) {
        drop(_event);
    }
}

#[derive(Default)]
struct RecordingMailer(Mutex<Vec<WebhookEvent>>);

impl RecordingMailer {
    fn events(&self) -> Vec<WebhookEvent> {
        self.0.lock().unwrap().clone()
    }
}

#[async_trait]
impl KeyCreatedMailer for RecordingMailer {
    async fn send(&self, event: WebhookEvent) {
        self.0.lock().unwrap().push(event);
    }
}

fn generated_event() -> GeneratedEvent {
    let value: TypedValue = serde_json::from_str(r#"{"send_invite_email":true}"#).unwrap();
    GeneratedEvent {
        data: GenerateKeyRequest::read(&value).unwrap(),
        response: rotated_response(r#"{"key":"sk-new","token_id":"tok-new","key_alias":"new"}"#),
    }
}

async fn generated_events(alerting: Vec<String>) -> Vec<WebhookEvent> {
    let records = Arc::new(Records::default());
    let tasks = Arc::new(Mutex::new(TaskTracker::new()));
    let recording = Arc::new(RecordingMailer::default());
    let mailer: Arc<dyn KeyCreatedMailer> = Arc::clone(&recording);
    let dispatch: Arc<dyn GeneratedDelivery> =
        dispatcher_with(&records, true, alerting, mailer, Arc::clone(&tasks));
    dispatch
        .deliver(generated_event(), KeyEventCaller::default(), None)
        .await;
    let tracker = tasks.lock().unwrap().clone();
    tracker.close();
    tracker.wait().await;
    recording.events()
}

#[tokio::test]
async fn dispatch_generated_sends_the_created_email() {
    let sent = generated_events(vec![String::from("email")]).await;
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].event, WebhookEventType::KeyCreated);
    assert!(generated_events(Vec::new()).await.is_empty());
}

fn token_row(text: &str) -> LiteLLMVerificationToken {
    serde_json::from_str(text).unwrap()
}

fn rotated_response(text: &str) -> GenerateKeyResponse {
    let value: TypedValue = serde_json::from_str(text).unwrap();
    GenerateKeyResponse::read(&value).unwrap()
}

fn masked_dump(text: &str) -> JsonValue {
    let value: JsonValue = serde_json::from_str(text).unwrap();
    SensitiveDataMasker::with_patterns(["key"], ["cost"]).mask(&value)
}

#[tokio::test]
async fn dispatch_deleted_schedules_one_audit_per_row_with_a_token() {
    let records = Arc::new(Records::default());
    let dispatch = dispatcher(&records, true);
    let request = KeyRequest {
        keys: Some(vec![String::from("sk-a")]),
        key_aliases: None,
    };
    let row = token_row(r#"{"token":"tok-a","key_alias":"alias-a"}"#);
    let rows = vec![row.clone(), token_row(r#"{"key_alias":"alias-b"}"#)];
    let response = JsonData::Object(Row::new());
    let caller = DeleteCaller::default();
    let expected_before = masked_dump(&row_dump(&row).unwrap());
    dispatch
        .deleted(DeletedKeyHookCall {
            request: &request,
            rows: &rows,
            response: &response,
            caller: &caller,
            litellm_changed_by: None,
        })
        .await
        .unwrap();
    let saved = records.0.lock().unwrap().clone();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].action, AuditAction::Deleted);
    assert_eq!(saved[0].object_id, "tok-a");
    assert_eq!(
        saved[0].updated_values,
        Some(JsonValue::Object(JsonMap::new()))
    );
    assert_eq!(saved[0].before_value, Some(expected_before));
}

#[tokio::test]
async fn dispatch_deleted_schedules_nothing_with_audit_off() {
    let records = Arc::new(Records::default());
    let dispatch = dispatcher(&records, false);
    let request = KeyRequest {
        keys: Some(vec![String::from("sk-a")]),
        key_aliases: None,
    };
    let rows = vec![token_row(r#"{"token":"tok-a","key_alias":"alias-a"}"#)];
    let response = JsonData::Object(Row::new());
    let caller = DeleteCaller::default();
    dispatch
        .deleted(DeletedKeyHookCall {
            request: &request,
            rows: &rows,
            response: &response,
            caller: &caller,
            litellm_changed_by: None,
        })
        .await
        .unwrap();
    assert!(records.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn dispatch_rotated_delivery_schedules_a_rotated_audit() {
    let records = Arc::new(Records::default());
    let delivery: Arc<dyn RotatedDelivery> = dispatcher(&records, true);
    let row = token_row(r#"{"token":"old-hash","key_alias":"old-alias"}"#);
    let response = rotated_response(r#"{"key":"sk-new","token_id":"tok-new","key_alias":"new"}"#);
    let expected_after = masked_dump(&response_dump(&response).unwrap());
    let event = RotatedEvent {
        data: None,
        row,
        response,
    };
    delivery
        .deliver(event, KeyEventCaller::default(), None)
        .await;
    let saved = records.0.lock().unwrap().clone();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].action, AuditAction::Rotated);
    assert_eq!(saved[0].object_id, "old-hash");
    assert_eq!(saved[0].updated_values, Some(expected_after));
}

#[tokio::test]
async fn dispatch_rotated_delivery_for_the_jobs_caller() {
    let records = Arc::new(Records::default());
    let delivery: Arc<dyn RotatedDelivery> = dispatcher(&records, true);
    let auth = system_principal(&SystemPrincipal::Jobs).unwrap();
    let caller = CreateCaller::from_auth(&auth).unwrap().key_event_caller();
    let event = RotatedEvent {
        data: None,
        row: token_row(r#"{"token":"old-hash"}"#),
        response: rotated_response(r#"{"key":"sk-new","token_id":"tok-new"}"#),
    };
    delivery
        .deliver(
            event,
            caller,
            Some(String::from(INTERNAL_JOBS_SERVICE_ACCOUNT)),
        )
        .await;
    let saved = records.0.lock().unwrap().clone();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].action, AuditAction::Rotated);
    assert_eq!(saved[0].object_id, "old-hash");
    assert_eq!(saved[0].changed_by.as_deref(), Some("system"));
    assert_eq!(
        saved[0]
            .changed_by_api_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("litellm_internal_jobs")
    );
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
