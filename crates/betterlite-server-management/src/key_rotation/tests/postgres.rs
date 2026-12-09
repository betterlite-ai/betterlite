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
use tokio_postgres::types::ToSql;

use super::super::manager::KeyRotationManager;
use super::super::ports::DueKeys as _;
use super::super::ports::ExpiredDeprecatedRows as _;
use super::super::ports::KeyRegenerator;
use super::super::ports::RotationScheduleWrites as _;
use super::super::postgres::PostgresRotationStore;
use super::fixtures::{
    DEPRECATED_TOKENS_SQL, INSERT_DEPRECATED_ROW_SQL, INSERT_ROTATING_KEY_SQL,
    ROTATION_SCHEDULE_SQL,
};
use super::{Fake, default_fake, manager, now, rotation_settings};
use crate::key_create_caller::CreateCaller;
use crate::key_management::error::CaughtFailure;
use crate::key_regenerate::ports::Regenerated;
use crate::key_regenerate::tests::db_effects::DbEffects;
use crate::key_regenerate::tests::doubles::{FixedRandom, TestDatabase, TestPolicy};
use crate::key_rotation_write::service::{
    Regeneration, Rotation, RotationSettings, RotationTime, execute_regeneration,
};

fn stamp(instant: DateTime<Utc>) -> NaiveDateTime {
    instant.naive_utc()
}

// The schedule columns one seeded key row carries; the other token columns take the table's defaults.
struct RotatingKey<'seed> {
    token: &'seed str,
    interval: Option<&'seed str>,
    count: i32,
    rotation_at: Option<DateTime<Utc>>,
    auto_rotate: bool,
}

async fn seed_rotating(database: &TestDatabase, key: RotatingKey<'_>) {
    let RotatingKey {
        token,
        interval,
        count,
        rotation_at,
        auto_rotate,
    } = key;
    let parameters: [&(dyn ToSql + Sync); 10] = [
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
    ];
    database
        .client()
        .await
        .execute(INSERT_ROTATING_KEY_SQL, &parameters)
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

async fn seed_standard_due(database: &TestDatabase, token: &str, count: i32) {
    seed_rotating(
        database,
        RotatingKey {
            token,
            interval: Some("30d"),
            count,
            rotation_at: None,
            auto_rotate: true,
        },
    )
    .await;
}

async fn first_due(database: &TestDatabase) -> LiteLLMVerificationToken {
    let store = database.store();
    PostgresRotationStore { store: &store }
        .find_due(now())
        .await
        .expect("the due select runs")
        .into_iter()
        .next()
        .expect("the due row is there")
}

async fn schedule_row(
    database: &TestDatabase,
    token: &str,
) -> (Option<i32>, Option<NaiveDateTime>, Option<NaiveDateTime>) {
    let row = database
        .client()
        .await
        .query_one(ROTATION_SCHEDULE_SQL, &[&token])
        .await
        .expect("the schedule row reads");
    (row.get(0), row.get(1), row.get(2))
}

async fn deprecated_active_id(database: &TestDatabase) -> String {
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
    active.get(0)
}

#[tokio::test]
async fn rotation_not_due() {
    let database = TestDatabase::start().await;
    seed_rotating(
        &database,
        RotatingKey {
            token: "hash-future",
            interval: Some("30d"),
            count: 0,
            rotation_at: Some(now() + TimeDelta::hours(1)),
            auto_rotate: true,
        },
    )
    .await;
    assert!(find_due(&database, now()).await.is_empty());
    database.close().await;
}

#[tokio::test]
async fn equality_is_due() {
    let database = TestDatabase::start().await;
    seed_rotating(
        &database,
        RotatingKey {
            token: "hash-equal",
            interval: Some("30d"),
            count: 0,
            rotation_at: Some(now()),
            auto_rotate: true,
        },
    )
    .await;
    assert_eq!(find_due(&database, now()).await, ["hash-equal"]);
    database.close().await;
}

#[tokio::test]
async fn auto_rotate_required() {
    let database = TestDatabase::start().await;
    seed_rotating(
        &database,
        RotatingKey {
            token: "hash-manual",
            interval: Some("30d"),
            count: 0,
            rotation_at: Some(now() - TimeDelta::hours(1)),
            auto_rotate: false,
        },
    )
    .await;
    assert!(find_due(&database, now()).await.is_empty());
    database.close().await;
}

#[rstest]
#[case::equal("row-equal", "token-equal", now(), 0_u64, &["token-equal"])]
#[case::past(
    "row-past",
    "token-past",
    now().checked_sub_signed(TimeDelta::seconds(1)).expect("a past instant"),
    1_u64,
    &[]
)]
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
    let parameters: [&(dyn ToSql + Sync); 4] = [&id, &token, &"active", &stamp(revoke_at)];
    client
        .execute(INSERT_DEPRECATED_ROW_SQL, &parameters)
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
        .all(|wanted| tokens.iter().any(|stored| stored.as_str() == *wanted));
    assert!(kept, "the remaining deprecated rows are {tokens:?}");
    database.close().await;
}

// the #[tokio::test] wrapper lives in tests.rs so its nextest name is key_rotation::tests::postgres_pinned_rows
pub(super) async fn postgres_pinned_rows() {
    let database = TestDatabase::start().await;
    seed_standard_due(&database, "hash-due", 4).await;
    seed_rotating(
        &database,
        RotatingKey {
            token: "hash-future",
            interval: Some("30d"),
            count: 0,
            rotation_at: Some(
                now()
                    .checked_add_signed(TimeDelta::days(1))
                    .expect("a later instant"),
            ),
            auto_rotate: true,
        },
    )
    .await;
    let due = find_due(&database, now()).await;
    assert_eq!(due, ["hash-due"]);
    let store = database.store();
    PostgresRotationStore { store: &store }
        .record(
            "hash-due",
            5,
            now(),
            now()
                .checked_add_signed(TimeDelta::days(30))
                .expect("a later instant"),
        )
        .await
        .expect("the schedule write lands");
    let (count, last, next) = schedule_row(&database, "hash-due").await;
    assert_eq!(count, Some(5_i32));
    assert_eq!(last, Some(stamp(now())));
    assert_eq!(
        next,
        Some(stamp(
            now()
                .checked_add_signed(TimeDelta::days(30))
                .expect("a later instant")
        ))
    );
    database.close().await;
}

// the #[tokio::test] wrapper lives in tests.rs so its nextest name is key_rotation::tests::postgres_failure_effects
pub(super) async fn postgres_failure_effects() {
    let database = TestDatabase::start().await;
    seed_standard_due(&database, "hash-due", 2).await;
    let key = first_due(&database).await;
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
    assert!(fake.recorded().hooks.is_empty());
    assert_eq!(fake.recorded().releases, 1);
    let (count, last, _next) = schedule_row(&database, "hash-due").await;
    assert_eq!(count, Some(2_i32));
    assert_eq!(last, None);
    database.close().await;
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
        let policy = TestPolicy;
        let randomness = FixedRandom { byte: 7 };
        let event_caller = caller.key_event_caller();
        let identity = caller.identity();
        let delegation = caller.delegation_caller(false);
        let settings = regeneration_settings(&config, &policy, &randomness);
        let time = regeneration_time(&reset, &database, self.now);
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
            Ok(response) => Ok(Regenerated::Typed(Box::new(response))),
            Err(error) => Err(CaughtFailure::from(error)),
        }
    }
}

fn regeneration_settings<'run>(
    config: &'run KeyRotationSettings,
    policy: &'run TestPolicy,
    randomness: &'run FixedRandom,
) -> RotationSettings<'run> {
    RotationSettings {
        config,
        upperbounds: None,
        policy,
        randomness,
    }
}

fn regeneration_time<'run>(
    reset: &'run BudgetResetSettings,
    database: &'run TimeZoneDatabase,
    now: DateTime<Utc>,
) -> RotationTime<'run> {
    RotationTime {
        now,
        reset,
        timezone: None,
        database,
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
    seed_standard_due(&database, "hash-due", 2).await;
    let existing = read_row(&database, "hash-due").await;
    let store = database.store();
    let fake = Fake {
        due: vec![existing],
        ..default_fake()
    };
    let settled = rotation_settings(Some("24h"));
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
    let active_id = deprecated_active_id(&database).await;
    assert_ne!(active_id, "hash-due");
    let (count, last, next) = schedule_row(&database, &active_id).await;
    assert_eq!(count, Some(3_i32));
    assert_eq!(last, Some(stamp(now())));
    assert_eq!(next, Some(stamp(now() + TimeDelta::days(30))));
    assert_eq!(fake.recorded().hooks.len(), 1);
    database.close().await;
}
