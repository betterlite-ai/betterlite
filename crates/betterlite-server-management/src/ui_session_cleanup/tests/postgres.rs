use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_key_lookup::jwt::{JwtError, JwtMappingSource};
use betterlite_auth::auth_read::jwt_rows::{JwtMappingFilter, JwtMappingRow};
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_user_writes::hash::hash_token_if_needed;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::sql::BASELINE;
use chrono::NaiveDateTime;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::types::ToSql;
use tokio_postgres::{Config, NoTls};

use super::support::{FakeHook, FixedClock, Shared, guard, now, shared};
use crate::key_archive::clock::SystemArchiveClock;
use crate::key_delete::error::KeyDeleteError;
use crate::key_delete::ports::{KeyGroupSync, KeyInvalidation};
use crate::key_delete::postgres::PostgresKeyDelete;
use crate::ui_session_cleanup::delete::KeyDeleteDeletion;
use crate::ui_session_cleanup::error::CleanupError;
use crate::ui_session_cleanup::manager::ExpiredUiSessionCleanupManager;
use crate::ui_session_cleanup::ports::ExpiredSessionKeyRows as _;
use crate::ui_session_cleanup::postgres::PostgresExpiredSessionKeys;

// the archive table B10129 writes, so the Postgres delete can be read back beside its archived row
const DELETED_TOKENS: &str = r#"CREATE TABLE IF NOT EXISTS "LiteLLM_DeletedVerificationToken" (
    "id" TEXT NOT NULL,
    "token" TEXT NOT NULL,
    "key_name" TEXT,
    "key_alias" TEXT,
    "soft_budget_cooldown" BOOLEAN NOT NULL DEFAULT false,
    "spend" DOUBLE PRECISION NOT NULL DEFAULT 0.0,
    "total_spend" DOUBLE PRECISION NOT NULL DEFAULT 0.0,
    "expires" TIMESTAMP(3),
    "models" TEXT[],
    "aliases" JSONB NOT NULL DEFAULT '{}',
    "config" JSONB NOT NULL DEFAULT '{}',
    "user_id" TEXT,
    "team_id" TEXT,
    "agent_id" TEXT,
    "project_id" TEXT,
    "permissions" JSONB NOT NULL DEFAULT '{}',
    "max_parallel_requests" INTEGER,
    "metadata" JSONB NOT NULL DEFAULT '{}',
    "blocked" BOOLEAN,
    "tpm_limit" BIGINT,
    "rpm_limit" BIGINT,
    "tpd_limit" BIGINT,
    "max_budget" DOUBLE PRECISION,
    "budget_duration" TEXT,
    "budget_reset_at" TIMESTAMP(3),
    "allowed_cache_controls" TEXT[] DEFAULT ARRAY[]::TEXT[],
    "allowed_routes" TEXT[] DEFAULT ARRAY[]::TEXT[],
    "key_type" TEXT,
    "policies" TEXT[] DEFAULT ARRAY[]::TEXT[],
    "access_group_ids" TEXT[] DEFAULT ARRAY[]::TEXT[],
    "model_spend" JSONB NOT NULL DEFAULT '{}',
    "model_max_budget" JSONB NOT NULL DEFAULT '{}',
    "budget_fallbacks" JSONB NOT NULL DEFAULT '{}',
    "router_settings" JSONB DEFAULT '{}',
    "budget_id" TEXT,
    "organization_id" TEXT,
    "object_permission_id" TEXT,
    "created_at" TIMESTAMP(3),
    "created_by" TEXT,
    "updated_at" TIMESTAMP(3),
    "updated_by" TEXT,
    "settings_updated_at" TIMESTAMP(3),
    "last_active" TIMESTAMP(3),
    "rotation_count" INTEGER DEFAULT 0,
    "auto_rotate" BOOLEAN DEFAULT false,
    "rotation_interval" TEXT,
    "last_rotation_at" TIMESTAMP(3),
    "key_rotation_at" TIMESTAMP(3),
    "deleted_at" TIMESTAMP(3) NOT NULL DEFAULT CURRENT_TIMESTAMP,
    "deleted_by" TEXT,
    "deleted_by_api_key" TEXT,
    "litellm_changed_by" TEXT,
    CONSTRAINT "LiteLLM_DeletedVerificationToken_pkey" PRIMARY KEY ("id")
)"#;

const FAILURES: &str = r#"CREATE TABLE IF NOT EXISTS test_failures ("stage" TEXT NOT NULL);
CREATE OR REPLACE FUNCTION key_delete_fail_insert() RETURNS TRIGGER AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM test_failures WHERE "stage" = TG_ARGV[0]) THEN
        RAISE EXCEPTION 'injected failure at %', TG_ARGV[0];
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER key_delete_fail_archive BEFORE INSERT ON "LiteLLM_DeletedVerificationToken" FOR EACH ROW EXECUTE FUNCTION key_delete_fail_insert('archive');"#;

const INSERT_KEY: &str = r#"INSERT INTO "LiteLLM_VerificationToken" ("token", "user_id", "team_id", "key_alias", "expires", "models") VALUES ($1, $2, $3, $4, $5::timestamp, ARRAY[]::TEXT[])"#;
const LIVE_COUNT: &str = r#"SELECT COUNT(*)::BIGINT FROM "LiteLLM_VerificationToken""#;
const ARCHIVED_COUNT: &str = r#"SELECT COUNT(*)::BIGINT FROM "LiteLLM_DeletedVerificationToken""#;
const INSERT_FAILURE: &str = r#"INSERT INTO test_failures ("stage") VALUES ($1)"#;

#[derive(Parser)]
struct PostgresEnvironment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn postgres_store(extra: Option<&str>) -> (PostgresFixture, Pool, PostgresStore) {
    let url = PostgresEnvironment::parse_from(["ui-session-cleanup-tests"])
        .url
        .map(SecretString::from);
    let mut statements = vec![BASELINE.to_owned(), DELETED_TOKENS.to_owned()];
    if let Some(extra_sql) = extra {
        statements.push(extra_sql.to_owned());
    }
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .unwrap();
    let config: Config = fixture.options.url.expose_secret().parse().unwrap();
    let pool = Pool::builder(Manager::new(config, NoTls))
        .max_size(4)
        .build()
        .unwrap();
    let store = PostgresStore {
        pool: Some(pool.clone()),
    };
    (fixture, pool, store)
}

fn moment(text: &str) -> NaiveDateTime {
    NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S").unwrap()
}

async fn insert_key(pool: &Pool, token: &str, team_id: &str, expires: Option<NaiveDateTime>) {
    let stored = hash_token_if_needed(token);
    let user_id = "owner";
    let key_alias: Option<&str> = None;
    let parameters: [&(dyn ToSql + Sync); 5] = [&stored, &user_id, &team_id, &key_alias, &expires];
    let client = pool.get().await.unwrap();
    client.execute(INSERT_KEY, &parameters).await.unwrap();
}

async fn live_count(pool: &Pool) -> i64 {
    let client = pool.get().await.unwrap();
    client.query_one(LIVE_COUNT, &[]).await.unwrap().get(0)
}

async fn archived_count(pool: &Pool) -> i64 {
    let client = pool.get().await.unwrap();
    client.query_one(ARCHIVED_COUNT, &[]).await.unwrap().get(0)
}

async fn set_failure(pool: &Pool, stage: &str) {
    let client = pool.get().await.unwrap();
    client.execute(INSERT_FAILURE, &[&stage]).await.unwrap();
}

fn tokens_of(rows: &[LiteLLMVerificationToken]) -> Vec<String> {
    rows.iter()
        .filter_map(|row| {
            row.token
                .as_ref()
                .map(|token| token.expose_secret().to_owned())
        })
        .collect()
}

struct NoMappings;

#[async_trait]
impl JwtMappingSource for NoMappings {
    async fn find_active_mapping(
        &self,
        _filter: &JwtMappingFilter,
    ) -> Result<Option<JwtMappingRow>, JwtError> {
        Ok(None)
    }

    async fn mappings_for_tokens(
        &self,
        _hashed_tokens: &[String],
    ) -> Result<Vec<JwtMappingRow>, JwtError> {
        Ok(Vec::new())
    }
}

struct NoEffects;

#[async_trait]
impl KeyInvalidation for NoEffects {
    async fn evict_jwt_mappings(&self, _cache_keys: &[String]) -> Result<(), KeyDeleteError> {
        Ok(())
    }

    async fn delete_key_object(&self, _hashed_token: &str) -> Result<(), KeyDeleteError> {
        Ok(())
    }
}

#[async_trait]
impl KeyGroupSync for NoEffects {
    async fn detach(
        &self,
        _key_token: &str,
        _previous_access_group_ids: &[String],
    ) -> Result<(), KeyDeleteError> {
        Ok(())
    }
}

async fn run_cleanup(
    store: &PostgresStore,
    hook_fails: bool,
    record: &Shared,
) -> Result<i64, CleanupError> {
    let rows = PostgresExpiredSessionKeys { store };
    let archive_clock = SystemArchiveClock;
    let stores = RoutedStores::writer_only(Arc::new(store.clone()));
    let tables = PostgresKeyDelete {
        stores: &stores,
        clock: &archive_clock,
    };
    let jwt = NoMappings;
    let effects = NoEffects;
    let deletion = KeyDeleteDeletion {
        tables: &tables,
        jwt: &jwt,
        invalidation: &effects,
        groups: &effects,
    };
    let hook = FakeHook {
        record: Arc::clone(record),
        fails: hook_fails,
    };
    let clock = FixedClock { now: now() };
    let manager = ExpiredUiSessionCleanupManager {
        rows: &rows,
        lock: None,
        deleter: &deletion,
        hook: &hook,
        clock: &clock,
        batch_size: 1000,
    };
    manager.cleanup_expired_keys().await
}

pub(super) async fn cleanup_expiry_boundary() {
    let (fixture, pool, store) = postgres_store(None).await;
    insert_boundary_rows(&pool).await;
    let rows = PostgresExpiredSessionKeys { store: &store };
    let found = rows
        .find_expired("litellm-dashboard", now(), 10)
        .await
        .unwrap();
    let mut tokens = tokens_of(&found);
    tokens.sort();
    assert_eq!(tokens, vec!["expired-a".to_owned(), "expired-b".to_owned()]);
    let limited = rows
        .find_expired("litellm-dashboard", now(), 1)
        .await
        .unwrap();
    assert_eq!(limited.len(), 1);
    pool.close();
    fixture.close_async().await.unwrap();
}

async fn insert_boundary_rows(pool: &Pool) {
    let dashboard = "litellm-dashboard";
    insert_key(
        pool,
        "expired-a",
        dashboard,
        Some(moment("2025-12-31T23:59:59")),
    )
    .await;
    insert_key(
        pool,
        "expired-b",
        dashboard,
        Some(moment("2025-12-30T00:00:00")),
    )
    .await;
    insert_key(
        pool,
        "equal",
        dashboard,
        Some(moment("2026-01-01T00:00:00")),
    )
    .await;
    insert_key(pool, "null-expiry", dashboard, None).await;
    insert_key(
        pool,
        "future",
        dashboard,
        Some(moment("2026-01-02T00:00:00")),
    )
    .await;
    insert_key(
        pool,
        "other-team",
        "team-other",
        Some(moment("2025-12-31T00:00:00")),
    )
    .await;
}

pub(super) async fn postgres_cleanup_effects() {
    effects_after_success().await;
    effects_after_failures().await;
}

async fn effects_after_success() {
    let (fixture, pool, store) = postgres_store(Some(FAILURES)).await;
    insert_expired_sessions(&pool).await;
    insert_key(
        &pool,
        "sk-live",
        "litellm-dashboard",
        Some(moment("2026-01-02T00:00:00")),
    )
    .await;
    let record = shared();
    assert_eq!(run_cleanup(&store, false, &record).await.unwrap(), 2);
    assert_eq!(live_count(&pool).await, 1);
    assert_eq!(archived_count(&pool).await, 2);
    assert_eq!(guard(&record).hooks.len(), 1);
    assert_eq!(guard(&record).hooks[0].rows.len(), 2);
    pool.close();
    fixture.close_async().await.unwrap();
}

async fn effects_after_failures() {
    effects_after_hook_failure().await;
    effects_after_archive_failure().await;
}

async fn effects_after_hook_failure() {
    let (fixture, pool, store) = postgres_store(Some(FAILURES)).await;
    insert_expired_sessions(&pool).await;
    let record = shared();
    assert_eq!(run_cleanup(&store, true, &record).await.unwrap(), 0);
    assert_eq!(live_count(&pool).await, 0);
    assert_eq!(archived_count(&pool).await, 2);
    assert_eq!(guard(&record).journal, vec!["hook".to_owned()]);
    pool.close();
    fixture.close_async().await.unwrap();
}

async fn effects_after_archive_failure() {
    let (fixture, pool, store) = postgres_store(Some(FAILURES)).await;
    insert_expired_sessions(&pool).await;
    let record = shared();
    set_failure(&pool, "archive").await;
    let deleted = run_cleanup(&store, false, &record).await.unwrap();
    let rows = (live_count(&pool).await, archived_count(&pool).await);
    assert_eq!((deleted, rows), (0, (2, 0)));
    assert!(guard(&record).hooks.is_empty());
    assert!(guard(&record).journal.is_empty());
    pool.close();
    fixture.close_async().await.unwrap();
}

async fn insert_expired_sessions(pool: &Pool) {
    insert_key(
        pool,
        "sk-session-a",
        "litellm-dashboard",
        Some(moment("2025-12-31T00:00:00")),
    )
    .await;
    insert_key(
        pool,
        "sk-session-b",
        "litellm-dashboard",
        Some(moment("2025-12-31T00:00:00")),
    )
    .await;
}
