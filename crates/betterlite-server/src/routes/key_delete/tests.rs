#![cfg(test)]

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::audit_events::Settings as AuditConfig;
use betterlite_config::sections::key_event_sinks::Settings;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_logging::budget_email::event::WebhookEvent;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_base::audit_events::enums::AuditAction;
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::audit_events::settings::ConfiguredAuditSettings;
use betterlite_server_base::audit_events::sink::SystemAuditClock;
use betterlite_server_management::key_delete::caller::DeleteCaller;
use betterlite_server_management::key_delete::response::{DeleteResponse, DeletedKeys};
use betterlite_server_management::key_event_sinks::ports::KeyCreatedMailer;
use betterlite_server_management::key_events::audit::{KeyAuditScheduler, KeyEventAudit};
use betterlite_server_management::key_info::access_support::empty_team_lookup;
use tokio_util::task::TaskTracker;

use super::deps::DeletedHookValues;
use crate::proxy_request_contracts::key::KeyRequest;
use crate::routes::key_update::events::KeyEventDispatch;
use crate::routes::tests::state_for;
use crate::state::audit_sink::Slot as AuditSinkSlot;
use crate::state::auth_key_lookup::Slot;
use crate::state::auth_key_lookup::tests::shared_config;

#[tokio::test]
async fn delete_route_evicts_through_the_slot_invalidation() {
    let state = state_for(&shared_config());
    assert!(Slot::install(&state).await.is_some(), "the slot installs");
    let shared = Slot::composed(&state.auth_key_lookup)
        .map(|composed| Arc::clone(&composed.invalidation))
        .expect("the installed slot hands out its writer");
    let built = super::deps::build(&state);
    let invalidation = built
        .invalidation
        .as_ref()
        .expect("the route holds the shared writer");
    assert!(Arc::ptr_eq(invalidation, &shared));
}

#[derive(Default)]
struct Records(Mutex<Vec<AuditLogRecord>>);

impl KeyAuditScheduler for Records {
    fn schedule(&self, record: AuditLogRecord) {
        self.0.lock().unwrap().push(record);
    }
}

fn recording_dispatch(records: &Arc<Records>) -> Arc<KeyEventDispatch> {
    let mailer: Arc<dyn KeyCreatedMailer> = Arc::new(SilentMailer);
    Arc::new(KeyEventDispatch {
        audit: KeyEventAudit {
            settings: Arc::new(ConfiguredAuditSettings {
                config: AuditConfig {
                    store_audit_logs: Some(true),
                    store_audit_logs_env: None,
                    audit_log_callbacks: Vec::new(),
                    s3_audit_callback_params: None,
                },
                callbacks: Vec::new(),
            }),
            clock: Arc::new(SystemAuditClock),
            new_id: Arc::new(|| String::from("delete-audit")),
            scheduler: Arc::<Records>::clone(records),
            litellm_proxy_admin_name: Some(String::from("admin")),
        },
        settings: Settings::default(),
        alerting: Vec::new(),
        mailer,
        tasks: Arc::new(Mutex::new(TaskTracker::new())),
        secrets: Arc::new(SecretLookup::environment_only()),
        teams: empty_team_lookup(),
    })
}

struct SilentMailer;

#[async_trait]
impl KeyCreatedMailer for SilentMailer {
    async fn send(&self, _event: WebhookEvent) {}
}

fn token_row(text: &str) -> LiteLLMVerificationToken {
    serde_json::from_str(text).unwrap()
}

#[tokio::test]
async fn deleted_hook_runs_on_the_tracker() {
    let records = Arc::new(Records::default());
    let dispatch = recording_dispatch(&records);
    let tasks = TaskTracker::new();
    let values = DeletedHookValues {
        request: KeyRequest {
            keys: Some(vec![String::from("sk-a")]),
            key_aliases: None,
        },
        rows: vec![
            token_row(r#"{"token":"tok-a","key_alias":"alias-a"}"#),
            token_row(r#"{"token":"tok-b","key_alias":"alias-b"}"#),
        ],
        response: DeleteResponse {
            deleted_keys: DeletedKeys::Count {
                deleted_keys: 2_u64,
            },
            failed_tokens: Vec::new(),
        },
        caller: DeleteCaller::default(),
        changed_by: Some(String::from("auditor")),
    };
    super::http::schedule_deleted_hook(&tasks, dispatch, values);
    tasks.close();
    tasks.wait().await;
    let saved = records.0.lock().unwrap().clone();
    assert_eq!(saved.len(), 2);
    let ids: Vec<&str> = saved
        .iter()
        .map(|record| record.object_id.as_str())
        .collect();
    assert_eq!(ids, ["tok-a", "tok-b"]);
    assert!(
        saved
            .iter()
            .all(|record| record.action == AuditAction::Deleted)
    );
}

#[test]
fn deleted_hook_reads_the_shared_audit_sink() {
    let state = state_for(&shared_config());
    let built = super::deps::build(&state);
    let parts = AuditSinkSlot::parts(&state);
    assert!(Arc::ptr_eq(&built.events.audit.settings, &parts.settings));
    assert!(Arc::ptr_eq(&built.events.audit.scheduler, &parts.scheduler));
}
