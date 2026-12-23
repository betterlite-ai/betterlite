#![cfg(test)]

mod custom_manager;

use std::collections::BTreeMap;
use std::future::ready;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::auth_prefetch::permission::lookup::{
    ObjectPermissionCache, PermissionAnswer, PermissionCacheError, PermissionError,
};
use betterlite_auth::auth_prefetch::permission::store::ObjectPermissionStore;
use betterlite_auth::auth_team_lookup::lookup::{TeamDatabase, TeamLookup};
use betterlite_auth::auth_team_lookup::ports::{StoreAnswer, TeamCache, TeamCacheError, TeamStore};
use betterlite_auth::auth_user_lookup::cadence::{Cadence, WallClock};
use betterlite_auth::resolved_key::factories::{SystemPrincipal, system_principal};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::audit_events::Settings as AuditConfig;
use betterlite_config::sections::key_event_sinks::Settings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMObjectPermissionTable};
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_db::resource_rows::access_group::AccessGroupTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_logging::budget_email::event::{WebhookEvent, WebhookEventType};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::structured::SensitiveDataMasker;
use betterlite_secret_managers::secret_contracts::options::{
    DeleteOptions, SecretOptions, SecretRotation, SecretWrite,
};
use betterlite_secret_managers::secret_contracts::stored_keys::error::StoredKeyError;
use betterlite_secret_managers::secret_contracts::stored_keys::{StoredKeyMap, StoredKeyWriter};
use betterlite_secret_managers::secret_contracts::{RotationError, SecretFuture};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::manager::ManagerState;
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_types::SecretAccessMode;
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
use betterlite_server_management::key_info::access_support::empty_team_lookup;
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

use super::{KeyEventDispatch, configured, updated};
use crate::key_create::effects::GeneratedDelivery;
use crate::proxy_request_contracts::key::KeyRequest;
use crate::routes::tests::state_for;
use crate::state::audit_sink::Slot as AuditSinkSlot;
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
    assert!(Arc::ptr_eq(&delivery.secrets, &state.shared.secrets));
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
        secrets: Arc::new(SecretLookup::environment_only()),
        teams: empty_team_lookup(),
    })
}

struct SilentMailer;

#[async_trait]
impl KeyCreatedMailer for SilentMailer {
    async fn send(&self, _event: WebhookEvent) {}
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
    let mailer: Arc<dyn KeyCreatedMailer> = Arc::<RecordingMailer>::clone(&recording);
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

#[derive(Debug, Clone, PartialEq)]
enum StoredCall {
    Read {
        name: String,
        params: Option<StoredKeyMap>,
    },
    Write {
        name: String,
        value: String,
        params: Option<StoredKeyMap>,
    },
    Delete {
        name: String,
        window: u32,
        params: Option<StoredKeyMap>,
    },
    Rotate {
        current: String,
        new: String,
        value: String,
        params: Option<StoredKeyMap>,
    },
}

type ReadFuture<'borrowed> = SecretFuture<'borrowed, Option<SecretString>, StoredKeyError>;
type MapFuture<'borrowed> = SecretFuture<'borrowed, StoredKeyMap, StoredKeyError>;
type RotateFuture<'borrowed> = SecretFuture<'borrowed, StoredKeyMap, RotationError<StoredKeyError>>;

struct RecordingStored {
    calls: Mutex<Vec<StoredCall>>,
}

impl RecordingStored {
    fn record(&self, call: StoredCall) {
        self.calls.lock().unwrap().push(call);
    }

    fn calls(&self) -> Vec<StoredCall> {
        self.calls.lock().unwrap().clone()
    }

    fn finished_read(&self, call: StoredCall) -> ReadFuture<'_> {
        self.record(call);
        Box::pin(ready(Ok(Some(SecretString::from("sk-stored")))))
    }

    fn finished_map(&self, call: StoredCall) -> MapFuture<'_> {
        self.record(call);
        Box::pin(ready(Ok(StoredKeyMap::new())))
    }

    fn finished_rotation(&self, call: StoredCall) -> RotateFuture<'_> {
        self.record(call);
        Box::pin(ready(Ok(StoredKeyMap::new())))
    }
}

fn read_call(secret_name: &str, options: SecretOptions<'_, StoredKeyMap>) -> StoredCall {
    StoredCall::Read {
        name: secret_name.to_owned(),
        params: options.optional_params.cloned(),
    }
}

fn write_call(write: &SecretWrite<'_, StoredKeyMap>) -> StoredCall {
    StoredCall::Write {
        name: write.secret_name.to_owned(),
        value: write.secret_value.expose_secret().to_owned(),
        params: write.options.optional_params.cloned(),
    }
}

fn delete_call(secret_name: &str, options: &DeleteOptions<'_, StoredKeyMap>) -> StoredCall {
    StoredCall::Delete {
        name: secret_name.to_owned(),
        window: options.recovery_window_in_days,
        params: options.operation.optional_params.cloned(),
    }
}

fn rotate_call(rotation: &SecretRotation<'_, StoredKeyMap>) -> StoredCall {
    StoredCall::Rotate {
        current: rotation.current_secret_name.to_owned(),
        new: rotation.new_secret_name.to_owned(),
        value: rotation.new_secret_value.expose_secret().to_owned(),
        params: rotation.options.optional_params.cloned(),
    }
}

impl StoredKeyWriter for RecordingStored {
    fn async_read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        options: SecretOptions<'borrowed, StoredKeyMap>,
    ) -> ReadFuture<'borrowed> {
        self.finished_read(read_call(secret_name, options))
    }

    fn async_write_secret<'borrowed>(
        &'borrowed self,
        write: SecretWrite<'borrowed, StoredKeyMap>,
    ) -> MapFuture<'borrowed> {
        self.finished_map(write_call(&write))
    }

    fn async_delete_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        options: DeleteOptions<'borrowed, StoredKeyMap>,
    ) -> MapFuture<'borrowed> {
        self.finished_map(delete_call(secret_name, &options))
    }

    fn async_rotate_secret<'borrowed>(
        &'borrowed self,
        rotation: SecretRotation<'borrowed, StoredKeyMap>,
    ) -> RotateFuture<'borrowed> {
        self.finished_rotation(rotate_call(&rotation))
    }
}

fn recording_writer() -> (Arc<RecordingStored>, Arc<dyn StoredKeyWriter>) {
    let recorder = Arc::new(RecordingStored {
        calls: Mutex::new(Vec::new()),
    });
    let writer: Arc<dyn StoredKeyWriter> = Arc::<RecordingStored>::clone(&recorder);
    (recorder, writer)
}

fn install_writer(lookup: &SecretLookup, writer: Arc<dyn StoredKeyWriter>) {
    let state = Arc::new(ManagerState {
        client: SecretManagerClient::Uninitialized,
        settings: None,
        system: None,
        access_mode: SecretAccessMode::ReadOnly,
        hosted_keys: None,
        writer: Some(writer),
    });
    *lookup.manager.write().unwrap() = Some(state);
}

fn lookup_with(writer: Arc<dyn StoredKeyWriter>) -> Arc<SecretLookup> {
    let lookup = Arc::new(SecretLookup::environment_only());
    install_writer(&lookup, writer);
    lookup
}

fn stored_settings(store_virtual_keys: bool) -> Settings {
    Settings {
        store_virtual_keys,
        prefix_for_stored_virtual_keys: "litellm/".to_owned(),
        description: None,
        tags: None,
        alerting: Vec::new(),
    }
}

fn stored_dispatcher(
    settings: Settings,
    secrets: Arc<SecretLookup>,
    teams: TeamLookup,
) -> Arc<KeyEventDispatch> {
    let mailer: Arc<dyn KeyCreatedMailer> = Arc::new(SilentMailer);
    Arc::new(KeyEventDispatch {
        audit: KeyEventAudit {
            settings: Arc::new(ConfiguredAuditSettings {
                config: AuditConfig {
                    store_audit_logs: Some(false),
                    store_audit_logs_env: None,
                    audit_log_callbacks: Vec::new(),
                    s3_audit_callback_params: None,
                },
                callbacks: Vec::new(),
            }),
            clock: Arc::new(SystemAuditClock),
            new_id: Arc::new(|| String::from("event-audit")),
            scheduler: Arc::new(Records::default()),
            litellm_proxy_admin_name: None,
        },
        settings,
        alerting: Vec::new(),
        mailer,
        tasks: Arc::new(Mutex::new(TaskTracker::new())),
        secrets,
        teams,
    })
}

async fn deliver_generated(dispatch: &Arc<KeyEventDispatch>, request: &str, response: &str) {
    let value: TypedValue = serde_json::from_str(request).unwrap();
    let event = GeneratedEvent {
        data: GenerateKeyRequest::read(&value).unwrap(),
        response: rotated_response(response),
    };
    let delivery: Arc<dyn GeneratedDelivery> = Arc::<KeyEventDispatch>::clone(dispatch);
    delivery
        .deliver(event, KeyEventCaller::default(), None)
        .await;
}

fn stored_delete_request() -> KeyRequest {
    KeyRequest {
        keys: Some(vec![String::from("sk-a")]),
        key_aliases: None,
    }
}

fn stored_delete_rows() -> Vec<LiteLLMVerificationToken> {
    vec![
        token_row(r#"{"token":"tok-a","key_alias":"alias-a"}"#),
        token_row(r#"{"token":"tok-b"}"#),
        token_row(r#"{"token":"tok-c","key_alias":"alias-c"}"#),
    ]
}

fn assert_stored_write(recorder: &RecordingStored, name: &str, value: &str) {
    assert_eq!(
        recorder.calls(),
        [StoredCall::Write {
            name: name.to_owned(),
            value: value.to_owned(),
            params: None,
        }]
    );
}

#[tokio::test]
async fn stored_generated_writes_alias() {
    let (recorder, writer) = recording_writer();
    let dispatch = stored_dispatcher(
        stored_settings(true),
        lookup_with(writer),
        empty_team_lookup(),
    );
    deliver_generated(
        &dispatch,
        r#"{"key_alias":"alias-a"}"#,
        r#"{"key":"sk-new-key","token_id":"tok-1","key_alias":"alias-a"}"#,
    )
    .await;
    assert_eq!(
        recorder.calls(),
        [StoredCall::Write {
            name: "litellm/alias-a".to_owned(),
            value: "sk-new-key".to_owned(),
            params: None,
        }]
    );
}

#[tokio::test]
async fn stored_generated_without_alias_uses_virtual_key_name() {
    let (recorder, writer) = recording_writer();
    let dispatch = stored_dispatcher(
        stored_settings(true),
        lookup_with(writer),
        empty_team_lookup(),
    );
    deliver_generated(
        &dispatch,
        "{}",
        r#"{"key":"sk-new-key","token_id":"tok-2"}"#,
    )
    .await;
    assert_eq!(
        recorder.calls(),
        [StoredCall::Write {
            name: "litellm/virtual-key-tok-2".to_owned(),
            value: "sk-new-key".to_owned(),
            params: None,
        }]
    );
}

#[tokio::test]
async fn stored_generated_with_store_off_writes_nothing() {
    let (recorder, writer) = recording_writer();
    let dispatch = stored_dispatcher(
        stored_settings(false),
        lookup_with(writer),
        empty_team_lookup(),
    );
    deliver_generated(
        &dispatch,
        r#"{"key_alias":"alias-a"}"#,
        r#"{"key":"sk-new-key","token_id":"tok-1","key_alias":"alias-a"}"#,
    )
    .await;
    assert!(recorder.calls().is_empty());
}

#[tokio::test]
async fn stored_rotated_moves_to_new_name() {
    let (recorder, writer) = recording_writer();
    let dispatch = stored_dispatcher(
        stored_settings(true),
        lookup_with(writer),
        empty_team_lookup(),
    );
    let delivery: Arc<dyn RotatedDelivery> = Arc::<KeyEventDispatch>::clone(&dispatch);
    delivery
        .deliver(
            RotatedEvent {
                data: None,
                row: token_row(r#"{"token":"sk-old-key","key_alias":"old-alias"}"#),
                response: rotated_response(
                    r#"{"key":"sk-new-key","token_id":"tok-1","key_alias":"new-alias"}"#,
                ),
            },
            KeyEventCaller::default(),
            None,
        )
        .await;
    assert_eq!(
        recorder.calls(),
        [StoredCall::Rotate {
            current: "litellm/old-alias".to_owned(),
            new: "litellm/new-alias".to_owned(),
            value: "sk-new-key".to_owned(),
            params: None,
        }]
    );
}

#[tokio::test]
async fn stored_updated_renames_alias() {
    let (recorder, writer) = recording_writer();
    let dispatch = stored_dispatcher(
        stored_settings(true),
        lookup_with(writer),
        empty_team_lookup(),
    );
    let delivery: Arc<dyn UpdatedDelivery> = Arc::<KeyEventDispatch>::clone(&dispatch);
    delivery
        .deliver(event(None), KeyEventCaller::default(), None)
        .await;
    assert_eq!(
        recorder.calls(),
        [
            StoredCall::Read {
                name: "litellm/old".to_owned(),
                params: None,
            },
            StoredCall::Rotate {
                current: "litellm/old".to_owned(),
                new: "litellm/new".to_owned(),
                value: "sk-stored".to_owned(),
                params: None,
            },
        ]
    );
}

#[tokio::test]
async fn stored_deleted_removes_each_alias_row() {
    let (recorder, writer) = recording_writer();
    let dispatch = stored_dispatcher(
        stored_settings(true),
        lookup_with(writer),
        empty_team_lookup(),
    );
    let request = stored_delete_request();
    let rows = stored_delete_rows();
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
    assert_eq!(
        recorder.calls(),
        [
            StoredCall::Delete {
                name: "litellm/alias-a".to_owned(),
                window: 7,
                params: None,
            },
            StoredCall::Delete {
                name: "litellm/alias-c".to_owned(),
                window: 7,
                params: None,
            },
        ]
    );
}

#[tokio::test]
async fn stored_cell_swap_uses_the_new_writer() {
    let (first, first_writer) = recording_writer();
    let (second, second_writer) = recording_writer();
    let lookup = Arc::new(SecretLookup::environment_only());
    install_writer(&lookup, first_writer);
    let dispatch = stored_dispatcher(
        stored_settings(true),
        Arc::clone(&lookup),
        empty_team_lookup(),
    );
    deliver_generated(
        &dispatch,
        r#"{"key_alias":"alias-one"}"#,
        r#"{"key":"sk-one","token_id":"tok-1","key_alias":"alias-one"}"#,
    )
    .await;
    install_writer(&lookup, second_writer);
    deliver_generated(
        &dispatch,
        r#"{"key_alias":"alias-two"}"#,
        r#"{"key":"sk-two","token_id":"tok-2","key_alias":"alias-two"}"#,
    )
    .await;
    assert_stored_write(&first, "litellm/alias-one", "sk-one");
    assert_stored_write(&second, "litellm/alias-two", "sk-two");
}

#[tokio::test]
async fn stored_team_settings_reach_the_writer() {
    let (recorder, writer) = recording_writer();
    let teams = team_lookup_with(r#"{"secret_manager_settings":{"namespace":"team-ns"}}"#);
    let dispatch = stored_dispatcher(stored_settings(true), lookup_with(writer), teams);
    deliver_generated(
        &dispatch,
        r#"{"key_alias":"alias-a","team_id":"team-1"}"#,
        r#"{"key":"sk-new-key","token_id":"tok-1","key_alias":"alias-a"}"#,
    )
    .await;
    let expected: StoredKeyMap = serde_json::from_str(r#"{"namespace":"team-ns"}"#).unwrap();
    assert_eq!(
        recorder.calls(),
        [StoredCall::Write {
            name: "litellm/alias-a".to_owned(),
            value: "sk-new-key".to_owned(),
            params: Some(expected),
        }]
    );
}

struct TeamSettingsCache(LiteLLMTeamTableCachedObj);

#[async_trait]
impl TeamCache for TeamSettingsCache {
    async fn read_team(
        &self,
        _key: &str,
    ) -> Result<Option<LiteLLMTeamTableCachedObj>, TeamCacheError> {
        Ok(Some(self.0.clone()))
    }

    async fn write_team(
        &self,
        _key: &str,
        _team: &LiteLLMTeamTableCachedObj,
        _ttl: f64,
    ) -> Result<(), TeamCacheError> {
        Ok(())
    }

    async fn cache_team(
        &self,
        _team_id: &str,
        _team: &mut LiteLLMTeamTableCachedObj,
    ) -> Result<(), TeamCacheError> {
        Ok(())
    }

    async fn read_access_group(
        &self,
        _key: &str,
    ) -> Result<Option<AccessGroupTable>, TeamCacheError> {
        Ok(None)
    }

    async fn cache_access_group(
        &self,
        _access_group_id: &str,
        _table: &AccessGroupTable,
    ) -> Result<(), TeamCacheError> {
        Ok(())
    }
}

#[async_trait]
impl ObjectPermissionCache for TeamSettingsCache {
    async fn read(&self, _key: &str) -> PermissionAnswer {
        Ok(None)
    }

    async fn write(
        &self,
        _key: &str,
        _permission: &LiteLLMObjectPermissionTable,
        _ttl: f64,
    ) -> Result<(), PermissionCacheError> {
        Ok(())
    }

    fn management_ttl(&self) -> f64 {
        0.0_f64
    }
}

#[async_trait]
impl TeamStore for TeamSettingsCache {
    async fn find_team(&self, _team_id: &str, _use_writer: bool) -> StoreAnswer<Option<JsonData>> {
        Ok(None)
    }

    async fn find_by_alias(&self, _team_alias: &str) -> StoreAnswer<Vec<JsonData>> {
        Ok(Vec::new())
    }

    async fn find_access_group(
        &self,
        _access_group_id: &str,
        _use_writer: bool,
    ) -> StoreAnswer<Option<JsonData>> {
        Ok(None)
    }
}

#[async_trait]
impl ObjectPermissionStore for TeamSettingsCache {
    async fn find_permission(&self, _id: &str) -> Result<Option<JsonData>, PermissionError> {
        Ok(None)
    }
}

fn team_lookup_with(metadata: &str) -> TeamLookup {
    let team: LiteLLMTeamTableCachedObj =
        serde_json::from_str(&format!(r#"{{"team_id":"team-1","metadata":{metadata}}}"#)).unwrap();
    let fake = Arc::new(TeamSettingsCache(team));
    let cache: Arc<dyn TeamCache> = Arc::<TeamSettingsCache>::clone(&fake);
    let permission_cache: Arc<dyn ObjectPermissionCache> = Arc::<TeamSettingsCache>::clone(&fake);
    let store: Arc<dyn TeamStore> = Arc::<TeamSettingsCache>::clone(&fake);
    let permission_reader: Arc<dyn ObjectPermissionStore> = Arc::<TeamSettingsCache>::clone(&fake);
    let permission_writer: Arc<dyn ObjectPermissionStore> = Arc::<TeamSettingsCache>::clone(&fake);
    TeamLookup {
        cache,
        permission_cache,
        database: Some(TeamDatabase {
            store,
            permission_reader,
            permission_writer,
        }),
        provisioner: None,
        cadence: Arc::new(Cadence::new(1_000, Arc::new(WallClock))),
        in_memory_ttl: 60,
    }
}
