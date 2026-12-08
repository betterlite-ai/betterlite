#![cfg(test)]

use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration as StdDuration;

use async_trait::async_trait;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_config::sections::key_rotation::Settings;
use betterlite_config::sections::key_rotation_write::Settings as KeyRotationSettings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::{
    AutoRotateFlag, DefaultFilledList, PydanticBool, ZeroRotationCount,
};
use betterlite_db::key_repository::decode::decode_token_record;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_base::key_fields::decode::TypedValue;
use betterlite_server_base::key_fields::regenerate::RegenerateKeyRequest;
use betterlite_server_base::key_fields::response::GenerateKeyResponse;
use chrono::{DateTime, NaiveDateTime, TimeDelta, Utc};
use jiff::tz::TimeZoneDatabase;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt;
use tracing_subscriber::fmt::MakeWriter;

use super::fixtures::{
    DEPRECATED_TOKENS_SQL, INSERT_DEPRECATED_ROW_SQL, INSERT_ROTATING_KEY_SQL,
    ROTATION_SCHEDULE_SQL,
};
use super::manager::KeyRotationManager;
use super::ports::{
    DueKeys, ExpiredDeprecatedRows, KeyRegenerator, RotatedHook, RotationClock, RotationLock,
    RotationScheduleWrites, RotationStoreError,
};
use super::postgres::PostgresRotationStore;
use super::registration::{Registration, SetupError, register, spawn_rotation};
use crate::key_create_caller::CreateCaller;
use crate::key_events::types::RotatedEvent;
use crate::key_management::error::CaughtFailure;
use crate::key_regenerate::ports::Regenerated;
use crate::key_rotation_write::service::{
    Regeneration, Rotation, RotationSettings, RotationTime, execute_regeneration,
};
use crate::key_rotation_write::tests::fixtures::database::TestDatabase;
use crate::key_rotation_write::tests::fixtures::database::effects::DbEffects;
use crate::key_rotation_write::tests::fixtures::support::{FixedRandom, TestPolicy};

fn instant(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .expect("the fixed instant parses")
        .with_timezone(&Utc)
}

fn now() -> DateTime<Utc> {
    instant("2026-05-06T07:08:09Z")
}

fn row(token: &str) -> LiteLLMVerificationToken {
    LiteLLMVerificationToken {
        token: Some(SecretString::from(token)),
        key_name: None,
        key_alias: None,
        spend: rust_decimal::Decimal::ZERO,
        total_spend: rust_decimal::Decimal::ZERO,
        max_budget: None,
        expires: None,
        models: Vec::new(),
        aliases: Default::default(),
        config: Default::default(),
        user_id: None,
        team_id: None,
        agent_id: None,
        project_id: None,
        max_parallel_requests: None,
        metadata: Default::default(),
        tpm_limit: None,
        rpm_limit: None,
        tpd_limit: None,
        budget_duration: None,
        budget_reset_at: None,
        allowed_cache_controls: DefaultFilledList::default(),
        allowed_routes: DefaultFilledList::default(),
        key_type: None,
        permissions: Default::default(),
        model_spend: Default::default(),
        model_max_budget: Default::default(),
        budget_fallbacks: BTreeMap::new(),
        soft_budget_cooldown: PydanticBool(false),
        blocked: None,
        litellm_budget_table: None,
        budget_id: None,
        org_id: None,
        created_at: None,
        created_by: None,
        updated_at: None,
        updated_by: None,
        settings_updated_at: None,
        last_active: None,
        object_permission_id: None,
        object_permission: None,
        access_group_ids: None,
        rotation_count: ZeroRotationCount(Some(0)),
        auto_rotate: AutoRotateFlag(Some(PydanticBool(true))),
        rotation_interval: None,
        last_rotation_at: None,
        key_rotation_at: None,
        router_settings: None,
        budget_limits: None,
    }
}

fn rotating(token: &str, interval: Option<&str>, count: i64) -> LiteLLMVerificationToken {
    let mut key = row(token);
    key.rotation_interval = interval.map(str::to_owned);
    key.rotation_count = ZeroRotationCount(Some(count));
    key
}

#[derive(Default)]
struct Recorded {
    calls: Vec<&'static str>,
    due_at: Vec<DateTime<Utc>>,
    cleanup_at: Vec<DateTime<Utc>>,
    acquire_ttls: Vec<i64>,
    releases: usize,
    requests: Vec<(RegenerateKeyRequest, CreateCaller, String)>,
    schedules: Vec<(String, i64, DateTime<Utc>, DateTime<Utc>)>,
    hooks: Vec<(RotatedEvent, CreateCaller, String)>,
}

struct Fake {
    now: DateTime<Utc>,
    due: Vec<LiteLLMVerificationToken>,
    due_error: bool,
    cleanup_error: bool,
    deprecated_rows: u64,
    has_cache: bool,
    acquire_answer: Option<bool>,
    typed: bool,
    token_id: Option<String>,
    fail_on: Option<String>,
    schedule_error: bool,
    hook_error: bool,
    state: Mutex<Recorded>,
}

impl Default for Fake {
    fn default() -> Self {
        Self {
            now: now(),
            due: Vec::new(),
            due_error: false,
            cleanup_error: false,
            deprecated_rows: 0,
            has_cache: true,
            acquire_answer: Some(true),
            typed: true,
            token_id: Some(String::from("new-hash")),
            fail_on: None,
            schedule_error: false,
            hook_error: false,
            state: Mutex::new(Recorded::default()),
        }
    }
}

impl Fake {
    fn recorded(&self) -> std::sync::MutexGuard<'_, Recorded> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn response(&self) -> GenerateKeyResponse {
        let mut fields = BTreeMap::from([
            (
                String::from("key"),
                JsonData::String(String::from("sk-new-secret")),
            ),
            (
                String::from("token"),
                JsonData::String(String::from("sk-new-secret")),
            ),
        ]);
        if let Some(token_id) = self.token_id.as_deref() {
            fields.insert(
                String::from("token_id"),
                JsonData::String(token_id.to_owned()),
            );
        }
        GenerateKeyResponse::read(&TypedValue {
            json: JsonData::Object(fields),
        })
        .expect("the fake response decodes")
    }
}

#[async_trait]
impl DueKeys for Fake {
    async fn find_due(
        &self,
        now: DateTime<Utc>,
    ) -> Result<Vec<LiteLLMVerificationToken>, RotationStoreError> {
        {
            let mut state = self.recorded();
            state.calls.push("find_due");
            state.due_at.push(now);
        }
        if self.due_error {
            return Err(RotationStoreError::Session(DbError::NoDbConnected));
        }
        Ok(self.due.clone())
    }
}

#[async_trait]
impl ExpiredDeprecatedRows for Fake {
    async fn delete_before(&self, now: DateTime<Utc>) -> Result<u64, RotationStoreError> {
        {
            let mut state = self.recorded();
            state.calls.push("delete_before");
            state.cleanup_at.push(now);
        }
        if self.cleanup_error {
            return Err(RotationStoreError::Session(DbError::NoDbConnected));
        }
        Ok(self.deprecated_rows)
    }
}

#[async_trait]
impl RotationScheduleWrites for Fake {
    async fn record(
        &self,
        new_hash: &str,
        rotation_count: i64,
        last_rotation_at: DateTime<Utc>,
        key_rotation_at: DateTime<Utc>,
    ) -> Result<(), RotationStoreError> {
        self.recorded().calls.push("record");
        if self.schedule_error {
            return Err(RotationStoreError::Route {
                message: String::from("the schedule write failed"),
            });
        }
        self.recorded().schedules.push((
            new_hash.to_owned(),
            rotation_count,
            last_rotation_at,
            key_rotation_at,
        ));
        Ok(())
    }
}

#[async_trait]
impl RotationLock for Fake {
    fn has_cache(&self) -> bool {
        self.has_cache
    }

    async fn acquire(&self, _cronjob_id: &str, ttl: i64) -> Option<bool> {
        self.recorded().acquire_ttls.push(ttl);
        self.acquire_answer
    }

    async fn release(&self, _cronjob_id: &str) {
        self.recorded().releases += 1;
    }
}

#[async_trait]
impl KeyRegenerator for Fake {
    async fn regenerate(
        &self,
        request: &RegenerateKeyRequest,
        existing: &LiteLLMVerificationToken,
        caller: &CreateCaller,
        changed_by: &str,
    ) -> Result<Regenerated, CaughtFailure> {
        self.recorded()
            .requests
            .push((request.clone(), caller.clone(), changed_by.to_owned()));
        let token = existing
            .token
            .as_ref()
            .map(|token| token.expose_secret().to_owned())
            .unwrap_or_default();
        if self.fail_on.as_deref() == Some(token.as_str()) {
            return Err(CaughtFailure::Failure {
                class: "Exception",
                message: String::from("the regeneration failed"),
            });
        }
        if self.typed {
            return Ok(Regenerated::Typed(self.response()));
        }
        Ok(Regenerated::Untyped)
    }
}

#[async_trait]
impl RotatedHook for Fake {
    async fn rotated(
        &self,
        event: RotatedEvent,
        caller: &CreateCaller,
        changed_by: &str,
    ) -> Result<(), CaughtFailure> {
        self.recorded()
            .hooks
            .push((event, caller.clone(), changed_by.to_owned()));
        if self.hook_error {
            return Err(CaughtFailure::Failure {
                class: "Exception",
                message: String::from("the hook failed"),
            });
        }
        Ok(())
    }
}

impl RotationClock for Fake {
    fn now(&self) -> DateTime<Utc> {
        self.now
    }
}

fn rotation_settings(grace: Option<&str>) -> Settings {
    Settings {
        enabled: true,
        check_interval_seconds: 86_400,
        lock_ttl_seconds: 600,
        grace_period: grace.map(str::to_owned),
    }
}

fn manager<'run>(
    fake: &'run Fake,
    settled: &'run Settings,
    reset: &'run BudgetResetSettings,
    database: &'run TimeZoneDatabase,
) -> KeyRotationManager<'run> {
    KeyRotationManager {
        due_keys: fake,
        deprecated: fake,
        schedule: fake,
        lock: Some(fake),
        regenerator: fake,
        hook: fake,
        clock: fake,
        settings: settled,
        reset,
        database,
    }
}

#[tokio::test]
async fn null_schedule_due() {
    let mut key = rotating("hash-null", Some("30d"), 0);
    key.key_rotation_at = None;
    let fake = Fake {
        due: vec![key],
        ..Fake::default()
    };
    let (settled, reset, database) = (
        rotation_settings(None),
        BudgetResetSettings::default(),
        TimeZoneDatabase::from_env(),
    );
    manager(&fake, &settled, &reset, &database)
        .process_rotations()
        .await;
    assert_eq!(fake.recorded().requests.len(), 1);
    assert!(fake.recorded().hooks.len() == 1);
}

#[tokio::test]
async fn no_redis_runs() {
    let fake = Fake {
        has_cache: false,
        due: vec![rotating("hash-plain", Some("30d"), 0)],
        ..Fake::default()
    };
    let (settled, reset, database) = (
        rotation_settings(None),
        BudgetResetSettings::default(),
        TimeZoneDatabase::from_env(),
    );
    let mut rotation = manager(&fake, &settled, &reset, &database);
    rotation.lock = None;
    rotation.process_rotations().await;
    let state = fake.recorded();
    assert!(state.acquire_ttls.is_empty());
    assert_eq!(state.calls, ["delete_before", "find_due", "record"]);
    assert_eq!(state.releases, 0);
}

#[tokio::test]
async fn lock_denied_skips() {
    let fake = Fake {
        acquire_answer: Some(false),
        due_error: true,
        ..Fake::default()
    };
    let (settled, reset, database) = (
        rotation_settings(None),
        BudgetResetSettings::default(),
        TimeZoneDatabase::from_env(),
    );
    manager(&fake, &settled, &reset, &database)
        .process_rotations()
        .await;
    let state = fake.recorded();
    assert!(state.due_at.is_empty());
    assert_eq!(state.releases, 0);
}

#[tokio::test]
async fn acquired_lock_released() {
    let fake = Fake::default();
    let (settled, reset, database) = (
        rotation_settings(None),
        BudgetResetSettings::default(),
        TimeZoneDatabase::from_env(),
    );
    manager(&fake, &settled, &reset, &database)
        .process_rotations()
        .await;
    let state = fake.recorded();
    assert_eq!(state.acquire_ttls, [600]);
    assert_eq!(state.releases, 1);
}

#[tokio::test]
async fn empty_cycle_releases() {
    let fake = Fake::default();
    let (settled, reset, database) = (
        rotation_settings(None),
        BudgetResetSettings::default(),
        TimeZoneDatabase::from_env(),
    );
    manager(&fake, &settled, &reset, &database)
        .process_rotations()
        .await;
    assert_eq!(fake.recorded().releases, 1);
    assert!(fake.recorded().requests.is_empty());
}

#[tokio::test]
async fn query_failure_releases() {
    let fake = Fake {
        due_error: true,
        ..Fake::default()
    };
    let (settled, reset, database) = (
        rotation_settings(None),
        BudgetResetSettings::default(),
        TimeZoneDatabase::from_env(),
    );
    manager(&fake, &settled, &reset, &database)
        .process_rotations()
        .await;
    let state = fake.recorded();
    assert_eq!(state.releases, 1);
    assert!(state.requests.is_empty());
}

#[tokio::test]
async fn cleanup_before_select() {
    let fake = Fake::default();
    let (settled, reset, database) = (
        rotation_settings(None),
        BudgetResetSettings::default(),
        TimeZoneDatabase::from_env(),
    );
    manager(&fake, &settled, &reset, &database)
        .process_rotations()
        .await;
    let state = fake.recorded();
    assert_eq!(state.calls.first(), Some(&"delete_before"));
    assert_eq!(state.calls.get(1), Some(&"find_due"));
    assert_eq!(state.cleanup_at, [now()]);
}

#[tokio::test]
async fn cleanup_failure_continues() {
    let fake = Fake {
        cleanup_error: true,
        due: vec![rotating("hash-plain", Some("30d"), 0)],
        ..Fake::default()
    };
    let (settled, reset, database) = (
        rotation_settings(None),
        BudgetResetSettings::default(),
        TimeZoneDatabase::from_env(),
    );
    manager(&fake, &settled, &reset, &database)
        .process_rotations()
        .await;
    let state = fake.recorded();
    assert_eq!(state.due_at, [now()]);
    assert_eq!(state.requests.len(), 1);
    assert_eq!(state.releases, 1);
}

#[tokio::test]
async fn key_failure_continues() {
    let fake = Fake {
        due: vec![
            rotating("hash-first", Some("30d"), 0),
            rotating("hash-second", Some("30d"), 0),
        ],
        fail_on: Some(String::from("hash-first")),
        ..Fake::default()
    };
    let (settled, reset, database) = (
        rotation_settings(None),
        BudgetResetSettings::default(),
        TimeZoneDatabase::from_env(),
    );
    manager(&fake, &settled, &reset, &database)
        .process_rotations()
        .await;
    let state = fake.recorded();
    assert_eq!(state.requests.len(), 2);
    assert_eq!(state.schedules.len(), 1);
    assert_eq!(state.schedules[0].0, "new-hash");
    assert_eq!(state.releases, 1);
}

#[tokio::test]
async fn new_token_schedule() {
    let fake = Fake {
        due: vec![rotating("hash-plain", Some("30d"), 2)],
        ..Fake::default()
    };
    let (settled, reset, database) = (
        rotation_settings(None),
        BudgetResetSettings::default(),
        TimeZoneDatabase::from_env(),
    );
    manager(&fake, &settled, &reset, &database)
        .process_rotations()
        .await;
    let state = fake.recorded();
    assert_eq!(state.schedules.len(), 1);
    let (token_id, count, last, next) = &state.schedules[0];
    assert_eq!(token_id, "new-hash");
    assert_eq!(*count, 3);
    assert_eq!(*last, now());
    assert_eq!(*next, now() + TimeDelta::days(30));
    assert_eq!(state.hooks.len(), 1);
}

#[tokio::test]
async fn missing_interval_skips_write() {
    let fake = Fake {
        due: vec![rotating("hash-plain", None, 0)],
        ..Fake::default()
    };
    let (settled, reset, database) = (
        rotation_settings(None),
        BudgetResetSettings::default(),
        TimeZoneDatabase::from_env(),
    );
    manager(&fake, &settled, &reset, &database)
        .process_rotations()
        .await;
    let state = fake.recorded();
    assert!(state.schedules.is_empty());
    assert_eq!(state.hooks.len(), 1);
}

#[tokio::test]
async fn untyped_response_skips_hook() {
    let fake = Fake {
        typed: false,
        due: vec![rotating("hash-plain", Some("30d"), 0)],
        ..Fake::default()
    };
    let (settled, reset, database) = (
        rotation_settings(None),
        BudgetResetSettings::default(),
        TimeZoneDatabase::from_env(),
    );
    manager(&fake, &settled, &reset, &database)
        .process_rotations()
        .await;
    let state = fake.recorded();
    assert!(state.schedules.is_empty());
    assert!(state.hooks.is_empty());
}

#[tokio::test]
async fn internal_jobs_principal() {
    let fake = Fake {
        due: vec![rotating("hash-plain", Some("30d"), 0)],
        ..Fake::default()
    };
    let (settled, reset, database) = (
        rotation_settings(None),
        BudgetResetSettings::default(),
        TimeZoneDatabase::from_env(),
    );
    manager(&fake, &settled, &reset, &database)
        .process_rotations()
        .await;
    let state = fake.recorded();
    let (_, caller, changed_by) = &state.requests[0];
    assert_eq!(caller.user_id.as_deref(), Some("system"));
    assert_eq!(caller.team_id.as_deref(), Some("system"));
    assert_eq!(
        caller.api_key.as_ref().map(|key| key.expose_secret()),
        Some("litellm_internal_jobs")
    );
    assert!(caller.is_proxy_admin());
    assert_eq!(changed_by, "litellm_internal_jobs");
    assert_eq!(state.hooks[0].2, "litellm_internal_jobs");
}

#[tokio::test]
async fn grace_empty_to_none() {
    let unset = Fake {
        due: vec![rotating("hash-plain", Some("30d"), 0)],
        ..Fake::default()
    };
    let (off, reset, database) = (
        rotation_settings(None),
        BudgetResetSettings::default(),
        TimeZoneDatabase::from_env(),
    );
    manager(&unset, &off, &reset, &database)
        .process_rotations()
        .await;
    assert!(
        unset.recorded().requests[0]
            .0
            .regenerate
            .grace_period
            .is_none()
    );
    let set = Fake {
        due: vec![rotating("hash-plain", Some("30d"), 0)],
        ..Fake::default()
    };
    let (on, reset, database) = (
        rotation_settings(Some("1h")),
        BudgetResetSettings::default(),
        TimeZoneDatabase::from_env(),
    );
    manager(&set, &on, &reset, &database)
        .process_rotations()
        .await;
    let grace = &set.recorded().requests[0].0.regenerate.grace_period;
    assert_eq!(
        grace.as_ref().and_then(|value| value.as_deref()),
        Some("1h")
    );
}

#[tokio::test]
async fn lock_ttl_floor_passes_through() {
    let fake = Fake::default();
    let mut settled = rotation_settings(None);
    settled.lock_ttl_seconds = 100;
    let (reset, database) = (BudgetResetSettings::default(), TimeZoneDatabase::from_env());
    manager(&fake, &settled, &reset, &database)
        .process_rotations()
        .await;
    assert_eq!(fake.recorded().acquire_ttls, [300]);
}

// ---------------------------------------------------------------------------
// scheduler registration
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    fn contents(&self) -> String {
        let bytes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8(bytes.clone()).expect("the captured log lines are UTF-8")
    }
}

impl io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for Captured {
    type Writer = Self;

    fn make_writer(&self) -> Self {
        self.clone()
    }
}

fn capture(level: tracing::Level) -> (Captured, DefaultGuard) {
    let buffer = Captured::default();
    let subscriber = fmt()
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .with_max_level(level)
        .with_writer(buffer.clone())
        .finish();
    (buffer, set_default(subscriber))
}

#[test]
fn missing_database_warns() {
    let (logs, _guard) = capture(tracing::Level::DEBUG);
    let outcome = register(&rotation_settings(None), false);
    assert!(matches!(outcome, Registration::MissingDatabase));
    assert!(logs.contents().contains("prisma_client not available"));
}

#[test]
fn setup_failure_warns() {
    let (logs, _guard) = capture(tracing::Level::DEBUG);
    let mut settled = rotation_settings(None);
    settled.check_interval_seconds = 0;
    let outcome = register(&settled, true);
    let Registration::Failed(SetupError::Interval { seconds }) = outcome else {
        panic!("a zero interval must fail setup, got another registration");
    };
    assert_eq!(seconds, 0);
    assert!(logs.contents().contains("Failed to setup key rotation job"));
}

#[test]
fn disabled_job_absent() {
    let (logs, _guard) = capture(tracing::Level::DEBUG);
    let mut settled = rotation_settings(None);
    settled.enabled = false;
    assert!(matches!(register(&settled, true), Registration::Disabled));
    assert!(logs.contents().contains("Key rotation disabled"));
}

#[tokio::test(start_paused = true)]
async fn shutdown_drains_rotation() {
    let calls = Arc::new(Mutex::new(0_usize));
    let counter = Arc::clone(&calls);
    let tasks = TaskTracker::new();
    let shutdown = CancellationToken::new();
    let handle = spawn_rotation(
        move || {
            let counter = Arc::clone(&counter);
            async move {
                *counter.lock().unwrap_or_else(PoisonError::into_inner) += 1;
            }
        },
        60,
        &tasks,
        &shutdown,
    )
    .expect("a positive interval spawns the job");
    tokio::time::advance(StdDuration::from_secs(59)).await;
    assert_eq!(*calls.lock().unwrap_or_else(PoisonError::into_inner), 0);
    tokio::time::advance(StdDuration::from_secs(1)).await;
    tokio::task::yield_now().await;
    assert_eq!(*calls.lock().unwrap_or_else(PoisonError::into_inner), 1);
    shutdown.cancel();
    tasks.close();
    tasks.wait().await;
    tokio::time::advance(StdDuration::from_secs(600)).await;
    tokio::task::yield_now().await;
    assert_eq!(*calls.lock().unwrap_or_else(PoisonError::into_inner), 1);
    handle.await.expect("the rotation task ends cleanly");
}

#[tokio::test]
async fn rotation_log_redaction() {
    let mut named = rotating("secret-hash-named", Some("30d"), 0);
    named.key_name = Some(String::from("friendly-name"));
    let mut aliased = rotating("secret-hash-aliased", Some("30d"), 0);
    aliased.key_alias = Some(String::from("alias-1"));
    let unnamed = rotating("secret-hash-unnamed", Some("30d"), 0);
    let fake = Fake {
        due: vec![named, aliased, unnamed],
        ..Fake::default()
    };
    let (settled, reset, database) = (
        rotation_settings(None),
        BudgetResetSettings::default(),
        TimeZoneDatabase::from_env(),
    );
    let (logs, _guard) = capture(tracing::Level::INFO);
    manager(&fake, &settled, &reset, &database)
        .process_rotations()
        .await;
    let text = logs.contents();
    assert!(text.contains("friendly-name"));
    assert!(text.contains("alias alias-1"));
    assert!(text.contains("unnamed key"));
    assert!(!text.contains("secret-hash-named"));
    assert!(!text.contains("secret-hash-aliased"));
    assert!(!text.contains("secret-hash-unnamed"));
}

// ---------------------------------------------------------------------------
// Postgres-backed scheduler facts
// ---------------------------------------------------------------------------

fn stamp(instant: DateTime<Utc>) -> NaiveDateTime {
    instant.naive_utc()
}

async fn seed_rotating(
    database: &TestDatabase,
    token: &str,
    interval: Option<&str>,
    count: i32,
    rotation_at: Option<DateTime<Utc>>,
    auto_rotate: bool,
) {
    database
        .client()
        .await
        .execute(
            INSERT_ROTATING_KEY_SQL,
            &[
                &token,
                &None::<String>,
                &None::<String>,
                &None::<String>,
                &None::<String>,
                &auto_rotate,
                &interval,
                &count,
                &rotation_at.map(stamp),
                &None::<NaiveDateTime>,
            ],
        )
        .await
        .expect("the scheduled key row inserts");
}

async fn find_due(database: &TestDatabase, at: DateTime<Utc>) -> Vec<String> {
    let store = database.store();
    PostgresRotationStore { store: &store }
        .find_due(at)
        .await
        .expect("the due select runs")
        .into_iter()
        .map(|key| {
            key.token
                .as_ref()
                .map(|token| token.expose_secret().to_owned())
                .unwrap_or_default()
        })
        .collect()
}

#[tokio::test]
async fn rotation_not_due() {
    let database = TestDatabase::start().await;
    seed_rotating(
        &database,
        "hash-future",
        Some("30d"),
        0,
        Some(now() + TimeDelta::hours(1)),
        true,
    )
    .await;
    assert!(find_due(&database, now()).await.is_empty());
}

#[tokio::test]
async fn equality_is_due() {
    let database = TestDatabase::start().await;
    seed_rotating(&database, "hash-equal", Some("30d"), 0, Some(now()), true).await;
    assert_eq!(find_due(&database, now()).await, ["hash-equal"]);
}

#[tokio::test]
async fn auto_rotate_required() {
    let database = TestDatabase::start().await;
    seed_rotating(
        &database,
        "hash-manual",
        Some("30d"),
        0,
        Some(now() - TimeDelta::hours(1)),
        false,
    )
    .await;
    assert!(find_due(&database, now()).await.is_empty());
}

#[tokio::test]
async fn revoke_equality_retained() {
    let database = TestDatabase::start().await;
    let client = database.client().await;
    let active = "active";
    for (id, token, revoke_at) in [
        ("row-equal", "token-equal", now()),
        ("row-past", "token-past", now() - TimeDelta::seconds(1)),
    ] {
        client
            .execute(
                INSERT_DEPRECATED_ROW_SQL,
                &[&id, &token, &active, &stamp(revoke_at)],
            )
            .await
            .expect("the deprecated row inserts");
    }
    let store = database.store();
    let deleted = PostgresRotationStore { store: &store }
        .delete_before(now())
        .await
        .expect("the cleanup runs");
    assert_eq!(deleted, 1);
    let remaining: Vec<String> = client
        .query(DEPRECATED_TOKENS_SQL, &[])
        .await
        .expect("the remaining deprecated rows read")
        .into_iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(remaining, ["token-equal"]);
}

#[tokio::test]
async fn postgres_pinned_rows() {
    let database = TestDatabase::start().await;
    seed_rotating(&database, "hash-due", Some("30d"), 4, None, true).await;
    seed_rotating(
        &database,
        "hash-future",
        Some("30d"),
        0,
        Some(now() + TimeDelta::days(1)),
        true,
    )
    .await;
    let due = find_due(&database, now()).await;
    assert_eq!(due, ["hash-due"]);
    let store = database.store();
    PostgresRotationStore { store: &store }
        .record("hash-due", 5, now(), now() + TimeDelta::days(30))
        .await
        .expect("the schedule write lands");
    let row = database
        .client()
        .await
        .query_one(ROTATION_SCHEDULE_SQL, &[&"hash-due"])
        .await
        .expect("the schedule row reads");
    let count: Option<i32> = row.get(0);
    let last: Option<NaiveDateTime> = row.get(1);
    let next: Option<NaiveDateTime> = row.get(2);
    assert_eq!(count, Some(5));
    assert_eq!(last, Some(stamp(now())));
    assert_eq!(next, Some(stamp(now() + TimeDelta::days(30))));
}

#[tokio::test]
async fn postgres_failure_effects() {
    let database = TestDatabase::start().await;
    seed_rotating(&database, "hash-due", Some("30d"), 2, None, true).await;
    let key = {
        let store = database.store();
        PostgresRotationStore { store: &store }
            .find_due(now())
            .await
            .expect("the due select runs")
            .into_iter()
            .next()
            .expect("the due row is there")
    };
    let fake = Fake {
        due: vec![key],
        token_id: Some(String::from("hash-that-was-never-stored")),
        ..Fake::default()
    };
    let store = database.store();
    let settled = rotation_settings(None);
    let reset = BudgetResetSettings::default();
    let database_tz = TimeZoneDatabase::from_env();
    let mut rotation = manager(&fake, &settled, &reset, &database_tz);
    let schedule = PostgresRotationStore { store: &store };
    rotation.schedule = &schedule;
    rotation.process_rotations().await;
    let state = fake.recorded();
    assert!(state.hooks.is_empty());
    assert_eq!(state.releases, 1);
    let row = database
        .client()
        .await
        .query_one(ROTATION_SCHEDULE_SQL, &[&"hash-due"])
        .await
        .expect("the untouched schedule row reads");
    let count: Option<i32> = row.get(0);
    let last: Option<NaiveDateTime> = row.get(1);
    assert_eq!(count, Some(2));
    assert_eq!(last, None);
}

// ---------------------------------------------------------------------------
// scheduled_due_key: the production scheduler with the real regeneration service
// ---------------------------------------------------------------------------

struct RealRegenerator {
    store: PostgresStore,
    now: DateTime<Utc>,
}

#[async_trait]
impl KeyRegenerator for RealRegenerator {
    async fn regenerate(
        &self,
        request: &RegenerateKeyRequest,
        existing: &LiteLLMVerificationToken,
        caller: &CreateCaller,
        changed_by: &str,
    ) -> Result<Regenerated, CaughtFailure> {
        let effects = DbEffects::new(self.store.clone(), self.now);
        let hashed = existing
            .token
            .as_ref()
            .map(|token| token.expose_secret().to_owned())
            .unwrap_or_default();
        let config = KeyRotationSettings::default();
        let reset = BudgetResetSettings::default();
        let database = TimeZoneDatabase::from_env();
        let policy = TestPolicy { allow: true };
        let randomness = FixedRandom { byte: 7 };
        let event_caller = caller.key_event_caller();
        let identity = caller.identity();
        let delegation = caller.delegation_caller(false);
        let settings = RotationSettings {
            config: &config,
            upperbounds: None,
            policy: &policy,
            randomness: &randomness,
        };
        let time = RotationTime {
            now: self.now,
            reset: &reset,
            timezone: None,
            database: &database,
        };
        let regeneration = Regeneration {
            existing,
            key: &hashed,
            hashed_key: &hashed,
            data: Some(request),
            caller: delegation,
            event_caller: &event_caller,
            identity: &identity,
            changed_by: Some(changed_by),
        };
        let rotation = Rotation {
            effects: &effects,
            settings: &settings,
            time: &time,
            input: &regeneration,
        };
        match execute_regeneration(&rotation).await {
            Ok(response) => Ok(Regenerated::Typed(response)),
            Err(error) => Err(CaughtFailure::from(error)),
        }
    }
}

async fn read_row(database: &TestDatabase, token: &str) -> LiteLLMVerificationToken {
    let stored = database
        .client()
        .await
        .query_one(
            r#"SELECT row_to_json(entry)::TEXT FROM "LiteLLM_VerificationToken" AS entry WHERE entry."token" = $1"#,
            &[&token],
        )
        .await
        .expect("the seeded row reads");
    let text: String = stored.get(0);
    decode_token_record(text.as_bytes()).expect("the seeded row decodes")
}

#[tokio::test]
async fn scheduled_due_key() {
    let database = TestDatabase::start().await;
    seed_rotating(&database, "hash-due", Some("30d"), 2, None, true).await;
    let existing = read_row(&database, "hash-due").await;
    let store = database.store();
    let fake = Fake {
        due: vec![existing],
        ..Fake::default()
    };
    let settled = rotation_settings(None);
    let reset = BudgetResetSettings::default();
    let database_tz = TimeZoneDatabase::from_env();
    let regenerator = RealRegenerator {
        store: store.clone(),
        now: now(),
    };
    let adapter = PostgresRotationStore { store: &store };
    let rotation = KeyRotationManager {
        due_keys: &adapter,
        deprecated: &adapter,
        schedule: &adapter,
        lock: None,
        regenerator: &regenerator,
        hook: &fake,
        clock: &fake,
        settings: &settled,
        reset: &reset,
        database: &database_tz,
    };
    rotation.process_rotations().await;
    let active = database
        .client()
        .await
        .query_opt(
            r#"SELECT "active_token_id" FROM "LiteLLM_DeprecatedVerificationToken" WHERE "token" = $1"#,
            &[&"hash-due"],
        )
        .await
        .expect("the deprecated row reads")
        .expect("the old key was deprecated");
    let active_id: String = active.get(0);
    assert_ne!(active_id, "hash-due");
    let schedule = database
        .client()
        .await
        .query_one(ROTATION_SCHEDULE_SQL, &[&active_id])
        .await
        .expect("the new token's schedule reads");
    let count: Option<i32> = schedule.get(0);
    let last: Option<NaiveDateTime> = schedule.get(1);
    let next: Option<NaiveDateTime> = schedule.get(2);
    assert_eq!(count, Some(3));
    assert_eq!(last, Some(stamp(now())));
    assert_eq!(next, Some(stamp(now() + TimeDelta::days(30))));
    assert_eq!(fake.recorded().hooks.len(), 1);
}
