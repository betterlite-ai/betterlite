use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_logging::budget_email::event::{EntityType, WebhookEvent, WebhookEventType};
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use betterlite_server_base::audit_events::identity::CallerIdentity;
use rust_decimal::Decimal;
use secrecy::{ExposeSecret, SecretString};
use tokio::sync::Notify;
use tokio::time::timeout;
use tokio_util::task::TaskTracker;

use super::support::audit::sink_harness;
use super::support::logs::capture_logs;
use super::support::rows::{auth, created_user, user};
use crate::key_event_sinks::ports::KeyCreatedMailer;
use crate::user_delete::audit::{UserAudit, UserAuditSubject};
use crate::user_delete::error::UserDeleteError;
use crate::user_delete::hook::{
    CreatedUser, CreatedUserDirectory, UserCreatedHook, UserCreatedHookError, created_event,
};

#[derive(Default)]
struct RecordingMailer {
    events: Mutex<Vec<WebhookEvent>>,
    notify: Notify,
}

impl RecordingMailer {
    fn events(&self) -> Vec<WebhookEvent> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl KeyCreatedMailer for RecordingMailer {
    async fn send(&self, event: WebhookEvent) {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event);
        self.notify.notify_one();
    }
}

#[derive(Default)]
struct StaticDirectory {
    user: Option<LiteLLMUserTable>,
    reads: AtomicUsize,
}

#[async_trait]
impl CreatedUserDirectory for StaticDirectory {
    async fn find_by_id(&self, user_id: &str) -> Result<Option<LiteLLMUserTable>, UserDeleteError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        Ok(self.user.clone().filter(|row| row.user_id == user_id))
    }
}

// returns the row only once the invitation email has gone out, so a wrong order fails the audit
struct EmailGatedDirectory {
    user: LiteLLMUserTable,
    mailer: Arc<RecordingMailer>,
}

#[async_trait]
impl CreatedUserDirectory for EmailGatedDirectory {
    async fn find_by_id(&self, user_id: &str) -> Result<Option<LiteLLMUserTable>, UserDeleteError> {
        if timeout(Duration::from_secs(2), self.mailer.notify.notified())
            .await
            .is_err()
        {
            return Ok(None);
        }
        Ok(Some(self.user.clone()).filter(|row| row.user_id == user_id))
    }
}

fn email_alerting() -> Vec<String> {
    vec![String::from("email")]
}

fn created_hook<'deps>(
    alerting: &'deps [String],
    mailer: Arc<RecordingMailer>,
    directory: Option<&'deps dyn CreatedUserDirectory>,
    audit: &'deps dyn UserAudit,
    tasks: &'deps TaskTracker,
) -> UserCreatedHook<'deps> {
    UserCreatedHook {
        alerting,
        mailer,
        directory,
        audit,
        tasks,
    }
}

async fn drain(tasks: &TaskTracker) {
    tasks.close();
    tasks.wait().await;
}

#[tokio::test]
async fn v1_email_payload() {
    let mailer = Arc::new(RecordingMailer::default());
    let tasks = TaskTracker::new();
    let audit = sink_harness(true);
    let response = CreatedUser {
        token: Some(SecretString::from("sk-invited")),
        spend: Some(Decimal::from(3_i32)),
        max_budget: Some(Decimal::from(25_i32)),
        user_id: Some(String::from("u-new")),
        user_email: Some(String::from("new@example.com")),
        team_id: Some(String::from("team-a")),
        key_alias: Some(String::from("invite-key")),
    };
    let alerting = email_alerting();
    let hook = created_hook(&alerting, Arc::clone(&mailer), None, &audit.audit, &tasks);
    hook.run(
        Some(true),
        &response,
        &auth(Some("creator"), "internal_user"),
    )
    .await
    .expect("the legacy email hook sends");
    drain(&tasks).await;

    let events = mailer.events();
    assert_eq!(events.len(), 1);
    let event = &events[0];
    assert_eq!(event.event, WebhookEventType::InternalUserCreated);
    assert_eq!(event.event_group, EntityType::User);
    assert_eq!(event.event_message, "Welcome to LiteLLM Proxy");
    assert_eq!(event.spend, Decimal::from(3_i32));
    assert_eq!(event.max_budget, Some(Decimal::from(25_i32)));
    assert_eq!(event.user_id.as_deref(), Some("u-new"));
    assert_eq!(event.user_email.as_deref(), Some("new@example.com"));
    assert_eq!(event.team_id.as_deref(), Some("team-a"));
    assert_eq!(event.key_alias.as_deref(), Some("invite-key"));
    assert_eq!(
        event.token.as_ref().map(ExposeSecret::expose_secret),
        Some("sk-invited")
    );
}

#[tokio::test]
async fn enterprise_absent_v1_fallback() {
    let (logs, _guard) = capture_logs();
    let mailer = Arc::new(RecordingMailer::default());
    let tasks = TaskTracker::new();
    let audit = sink_harness(true);
    let alerting = email_alerting();
    let hook = created_hook(&alerting, Arc::clone(&mailer), None, &audit.audit, &tasks);
    hook.run(
        Some(true),
        &created_user("u-new"),
        &auth(Some("creator"), "internal_user"),
    )
    .await
    .expect("the missing enterprise package falls back to the legacy hook");
    drain(&tasks).await;

    assert_eq!(mailer.events().len(), 1);
    assert!(
        logs.contents().contains(&format!(
            "Defaulting to using Legacy Email Hooks.{}",
            CommonProxyErrors::MissingEnterprisePackage.as_str()
        )),
        "the V2 probe warning is logged: {}",
        logs.contents()
    );
}

#[tokio::test]
async fn email_false_no_probe() {
    let (logs, _guard) = capture_logs();
    let mailer = Arc::new(RecordingMailer::default());
    let tasks = TaskTracker::new();
    let audit = sink_harness(true);
    let directory = StaticDirectory {
        user: Some(user("u-new")),
        reads: AtomicUsize::new(0),
    };
    // the alerting list lacks email, so a probe or send would raise
    let hook = created_hook(
        &[],
        Arc::clone(&mailer),
        Some(&directory),
        &audit.audit,
        &tasks,
    );
    hook.run(
        Some(false),
        &created_user("u-new"),
        &auth(Some("creator"), "internal_user"),
    )
    .await
    .expect("send_invite_email=false sends nothing");
    drain(&tasks).await;
    assert!(mailer.events().is_empty());
    assert!(logs.contents().is_empty(), "{}", logs.contents());
}

#[tokio::test]
async fn email_none_no_probe() {
    let (logs, _guard) = capture_logs();
    let mailer = Arc::new(RecordingMailer::default());
    let tasks = TaskTracker::new();
    let audit = sink_harness(true);
    let directory = StaticDirectory {
        user: Some(user("u-new")),
        reads: AtomicUsize::new(0),
    };
    let hook = created_hook(
        &[],
        Arc::clone(&mailer),
        Some(&directory),
        &audit.audit,
        &tasks,
    );
    hook.run(
        None,
        &created_user("u-new"),
        &auth(Some("creator"), "internal_user"),
    )
    .await
    .expect("an absent send_invite_email sends nothing");
    drain(&tasks).await;
    assert!(mailer.events().is_empty());
    assert!(logs.contents().is_empty(), "{}", logs.contents());
}

#[tokio::test]
async fn email_missing_config() {
    let mailer = Arc::new(RecordingMailer::default());
    let tasks = TaskTracker::new();
    let audit = sink_harness(true);
    let hook = created_hook(&[], Arc::clone(&mailer), None, &audit.audit, &tasks);
    let error = hook
        .run(
            Some(true),
            &created_user("u-new"),
            &auth(Some("creator"), "internal_user"),
        )
        .await
        .expect_err("email alerting is not configured");
    assert!(matches!(error, UserCreatedHookError::EmailAlertingNotSetup));
    assert_eq!(
        error.to_string(),
        "Email alerting not setup on config.yaml. Please set `alerting=['email']. \nDocs: https://docs.litellm.ai/docs/proxy/email`"
    );
    assert!(mailer.events().is_empty());
    drain(&tasks).await;
    assert!(audit.records().is_empty());
}

#[tokio::test]
async fn email_before_audit() {
    let mailer = Arc::new(RecordingMailer::default());
    let tasks = TaskTracker::new();
    let harness = sink_harness(true);
    let directory = EmailGatedDirectory {
        user: user("u-new"),
        mailer: Arc::clone(&mailer),
    };
    let alerting = email_alerting();
    let hook = created_hook(
        &alerting,
        Arc::clone(&mailer),
        Some(&directory),
        &harness.audit,
        &tasks,
    );
    hook.run(
        Some(true),
        &created_user("u-new"),
        &auth(Some("creator"), "internal_user"),
    )
    .await
    .expect("the invitation goes out before the audit reads the user row");
    drain(&tasks).await;
    harness.drain().await;

    assert_eq!(mailer.events().len(), 1);
    assert_eq!(harness.records().len(), 1, "the audit ran after the email");
}

#[tokio::test]
async fn event_defaults() {
    let event = created_event(&CreatedUser::default());
    assert_eq!(event.event, WebhookEventType::InternalUserCreated);
    assert_eq!(event.event_group, EntityType::User);
    assert_eq!(event.event_message, "Welcome to LiteLLM Proxy");
    assert_eq!(event.spend, Decimal::ZERO);
    assert_eq!(event.max_budget, None);
    assert_eq!(event.user_id, None);
    assert_eq!(event.user_email, None);
    assert_eq!(event.team_id, None);
    assert_eq!(event.key_alias, None);
    assert!(event.token.is_none());
}

#[tokio::test]
async fn audit_missing_db_warns() {
    let (logs, _guard) = capture_logs();
    let mailer = Arc::new(RecordingMailer::default());
    let tasks = TaskTracker::new();
    let harness = sink_harness(true);
    let hook = created_hook(&[], mailer, None, &harness.audit, &tasks);
    hook.run(
        None,
        &created_user("u-new"),
        &auth(Some("creator"), "internal_user"),
    )
    .await
    .expect("the audit try only warns");
    drain(&tasks).await;
    harness.drain().await;
    assert!(harness.records().is_empty());
    assert!(
        logs.contents().contains(&format!(
            "Unable to create audit log for user on `/user/new` - {}",
            CommonProxyErrors::DbNotConnectedError.as_str()
        )),
        "the database warning is logged: {}",
        logs.contents()
    );
}

#[tokio::test]
async fn audit_missing_id_warns() {
    let (logs, _guard) = capture_logs();
    let mailer = Arc::new(RecordingMailer::default());
    let tasks = TaskTracker::new();
    let harness = sink_harness(true);
    let directory = StaticDirectory::default();
    let hook = created_hook(&[], mailer, Some(&directory), &harness.audit, &tasks);
    let mut response = created_user("u-new");
    response.user_id = None;
    hook.run(None, &response, &auth(Some("creator"), "internal_user"))
        .await
        .expect("the audit try only warns");
    drain(&tasks).await;
    harness.drain().await;
    assert!(harness.records().is_empty());
    assert_eq!(directory.reads.load(Ordering::SeqCst), 0);
    assert!(
        logs.contents()
            .contains("no user_id returned for the newly created user"),
        "the missing id warning is logged: {}",
        logs.contents()
    );
}

#[tokio::test]
async fn audit_missing_row_warns() {
    let (logs, _guard) = capture_logs();
    let mailer = Arc::new(RecordingMailer::default());
    let tasks = TaskTracker::new();
    let harness = sink_harness(true);
    let directory = StaticDirectory::default();
    let hook = created_hook(&[], mailer, Some(&directory), &harness.audit, &tasks);
    hook.run(
        None,
        &created_user("u-new"),
        &auth(Some("creator"), "internal_user"),
    )
    .await
    .expect("the audit try only warns");
    drain(&tasks).await;
    harness.drain().await;
    assert!(harness.records().is_empty());
    assert_eq!(directory.reads.load(Ordering::SeqCst), 1);
    assert!(
        logs.contents()
            .contains("no user row found for user_id=u-new"),
        "the missing row warning is logged: {}",
        logs.contents()
    );
}

#[tokio::test]
async fn created_audit_values() {
    let mailer = Arc::new(RecordingMailer::default());
    let tasks = TaskTracker::new();
    let harness = sink_harness(true);
    let directory = StaticDirectory {
        user: Some(user("u-new")),
        reads: AtomicUsize::new(0),
    };
    let hook = created_hook(&[], mailer, Some(&directory), &harness.audit, &tasks);
    hook.run(
        None,
        &created_user("u-new"),
        &auth(Some("creator"), "proxy_admin"),
    )
    .await
    .expect("the created audit is scheduled");
    drain(&tasks).await;
    harness.drain().await;

    let records = harness.records();
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record.table_name, AuditTable::User);
    assert_eq!(record.action, AuditAction::Created);
    assert_eq!(record.object_id, "u-new");
    assert_eq!(record.changed_by.as_deref(), Some("creator"));
    assert!(record.before_value.is_none());
    // LiteLLM's Json field turns after_value's row text into the object the column stores
    let Some(JsonValue::Object(after)) = &record.updated_values else {
        panic!(
            "the created audit carries the row dump: {:?}",
            record.updated_values
        );
    };
    assert_eq!(
        after.get("user_id").and_then(JsonValue::as_str),
        Some("u-new")
    );
    assert_eq!(
        after.get("user_email").and_then(JsonValue::as_str),
        Some("u-new@example.com")
    );
}

#[tokio::test]
async fn disabled_sink_stores_nothing() {
    // the sink itself is disabled: the same scheduling call stores nothing
    let disabled = sink_harness(false);
    assert!(
        !disabled.audit.enabled(),
        "the user delete hook reads the sink's own setting"
    );
    disabled
        .audit
        .schedule_created(&UserAuditSubject {
            user: &user("u-new"),
            caller: &CallerIdentity::default(),
            changed_by: Some("creator"),
        })
        .expect("a disabled sink refuses without an error");
    disabled.drain().await;
    assert!(disabled.records().is_empty());
}
