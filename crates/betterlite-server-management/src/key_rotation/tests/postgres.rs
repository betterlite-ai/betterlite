use async_trait::async_trait;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_config::sections::key_rotation_write::Settings as KeyRotationSettings;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_repository::decode::decode_token_record;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_base::key_fields::regenerate::RegenerateKeyRequest;
use chrono::{DateTime, NaiveDateTime, TimeDelta, Utc};
use jiff::tz::TimeZoneDatabase;
use rstest::rstest;
use secrecy::ExposeSecret as _;

use super::super::fixtures::{
    DEPRECATED_TOKENS_SQL, INSERT_DEPRECATED_ROW_SQL, INSERT_ROTATING_KEY_SQL,
    ROTATION_SCHEDULE_SQL,
};
use super::super::manager::KeyRotationManager;
use super::super::ports::DueKeys as _;
use super::super::ports::ExpiredDeprecatedRows as _;
use super::super::ports::KeyRegenerator;
use super::super::ports::RotationScheduleWrites as _;
use super::super::postgres::PostgresRotationStore;
use super::{Fake, default_fake, manager, now, rotation_settings};
use crate::key_create_caller::CreateCaller;
use crate::key_management::error::CaughtFailure;
use crate::key_regenerate::ports::Regenerated;
use crate::key_rotation_write::service::{
    Regeneration, Rotation, RotationSettings, RotationTime, execute_regeneration,
};
use crate::key_rotation_write::tests::fixtures::database::TestDatabase;
use crate::key_rotation_write::tests::fixtures::database::effects::DbEffects;
use crate::key_rotation_write::tests::fixtures::support::{FixedRandom, TestPolicy};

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

#[rstest]
#[case::equal("row-equal", "token-equal", now(), 0_u64, &["token-equal"])]
#[case::past("row-past", "token-past", now() - TimeDelta::seconds(1), 1_u64, &[])]
#[tokio::test]
async fn revoke_equality_retained(
    #[case] id: &'static str,
    #[case] token: &'static str,
    #[case] revoke_at: DateTime<Utc>,
    #[case] deleted: u64,
    #[case] remaining: &'static [&'static str],
) {
    let database = TestDatabase::start().await;
    let client = database.client().await;
    client
        .execute(
            INSERT_DEPRECATED_ROW_SQL,
            &[&id, &token, &"active", &stamp(revoke_at)],
        )
        .await
        .expect("the deprecated row inserts");
    let store = database.store();
    let removed = PostgresRotationStore { store: &store }
        .delete_before(now())
        .await
        .expect("the cleanup runs");
    assert_eq!(removed, deleted);
    let tokens: Vec<String> = client
        .query(DEPRECATED_TOKENS_SQL, &[])
        .await
        .expect("the remaining deprecated rows read")
        .into_iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(tokens.len(), remaining.len());
    let kept = remaining
        .iter()
        .all(|wanted| tokens.iter().any(|token| token.as_str() == *wanted));
    assert!(kept, "the remaining deprecated rows are {tokens:?}");
}

// the #[tokio::test] wrapper lives in tests.rs so its nextest name is key_rotation::tests::postgres_pinned_rows
pub(super) async fn postgres_pinned_rows() {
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

// the #[tokio::test] wrapper lives in tests.rs so its nextest name is key_rotation::tests::postgres_failure_effects
pub(super) async fn postgres_failure_effects() {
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
        ..default_fake()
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

// scheduled_due_key: the production scheduler with the real regeneration service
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
        ..default_fake()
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
