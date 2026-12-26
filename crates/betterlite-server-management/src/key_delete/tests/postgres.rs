use std::sync::Arc;

use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::key_user_writes::hash::hash_token_if_needed;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::sql::BASELINE;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::types::ToSql;
use tokio_postgres::{Config, NoTls};

use super::{Fake, admin, aliases, hashed, keys, user};
use crate::key_archive::clock::SystemArchiveClock;
use crate::key_delete::caller::DeleteCaller;
use crate::key_delete::error::KeyDeleteError;
use crate::key_delete::postgres::PostgresKeyDelete;
use crate::key_delete::response::{DeleteOutcome, DeletedKeys};
use crate::key_delete::service::KeyDeleteService;
use crate::proxy_request_contracts::key::KeyRequest;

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

// a stage raises inside an ordered write; the sequence survives rollback, so it counts retries
const FAILURES: &str = r#"CREATE TABLE IF NOT EXISTS test_failures ("stage" TEXT NOT NULL);
CREATE SEQUENCE IF NOT EXISTS test_delete_attempts;
CREATE OR REPLACE FUNCTION key_delete_fail_insert() RETURNS TRIGGER AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM test_failures WHERE "stage" = TG_ARGV[0]) THEN
        RAISE EXCEPTION 'injected failure at %', TG_ARGV[0];
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE OR REPLACE FUNCTION key_delete_fail_delete() RETURNS TRIGGER AS $$
BEGIN
    PERFORM nextval('test_delete_attempts');
    IF EXISTS (SELECT 1 FROM test_failures WHERE "stage" = TG_ARGV[0]) THEN
        RAISE EXCEPTION 'injected failure at %', TG_ARGV[0];
    END IF;
    RETURN OLD;
END;
$$ LANGUAGE plpgsql;
CREATE OR REPLACE FUNCTION key_delete_require_archived() RETURNS TRIGGER AS $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM "LiteLLM_DeletedVerificationToken" WHERE "token" = OLD."token") THEN
        RAISE EXCEPTION 'key % was deleted before it was archived', OLD."token";
    END IF;
    RETURN OLD;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER key_delete_fail_archive BEFORE INSERT ON "LiteLLM_DeletedVerificationToken" FOR EACH ROW EXECUTE FUNCTION key_delete_fail_insert('archive');
CREATE TRIGGER key_delete_fail_key BEFORE DELETE ON "LiteLLM_VerificationToken" FOR EACH ROW EXECUTE FUNCTION key_delete_fail_delete('key-delete');
CREATE TRIGGER key_delete_require_archived BEFORE DELETE ON "LiteLLM_VerificationToken" FOR EACH ROW EXECUTE FUNCTION key_delete_require_archived();"#;

const INSERT_KEY: &str = r#"INSERT INTO "LiteLLM_VerificationToken" ("token", "user_id", "team_id", "key_alias", "models") VALUES ($1, $2, $3, $4, ARRAY[]::TEXT[])"#;
const INSERT_TEAM: &str = r#"INSERT INTO "LiteLLM_TeamTable"
    ("team_id", "admins", "members", "members_with_roles", "models")
    VALUES ($1, ARRAY[]::TEXT[], ARRAY[]::TEXT[], $2::TEXT::JSONB, ARRAY[]::TEXT[])"#;
const LIVE_COUNT: &str = r#"SELECT COUNT(*)::BIGINT FROM "LiteLLM_VerificationToken""#;
const LIVE_EXISTS: &str =
    r#"SELECT EXISTS (SELECT 1 FROM "LiteLLM_VerificationToken" WHERE "token" = $1)"#;
const ARCHIVED_COUNT: &str = r#"SELECT COUNT(*)::BIGINT FROM "LiteLLM_DeletedVerificationToken""#;
const ARCHIVED_TOKEN: &str =
    r#"SELECT "token" FROM "LiteLLM_DeletedVerificationToken" WHERE "key_alias" = $1"#;
const ARCHIVED_ACTORS: &str = r#"SELECT "deleted_by", "deleted_by_api_key", "litellm_changed_by" FROM "LiteLLM_DeletedVerificationToken" WHERE "token" = $1"#;
const INSERT_FAILURE: &str = r#"INSERT INTO test_failures ("stage") VALUES ($1)"#;
const CLEAR_FAILURES: &str = "DELETE FROM test_failures";
const DELETE_ATTEMPTS: &str = "SELECT last_value::BIGINT FROM test_delete_attempts";

#[derive(Parser)]
struct PostgresEnvironment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn postgres_store(extra: Option<&str>) -> (PostgresFixture, Pool, PostgresStore) {
    let url = PostgresEnvironment::parse_from(["key-delete-tests"])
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

async fn insert_key(
    pool: &Pool,
    token: &str,
    user_id: Option<&str>,
    team_id: Option<&str>,
    alias: Option<&str>,
) {
    let stored = hash_token_if_needed(token);
    let parameters: [&(dyn ToSql + Sync); 4] = [&stored, &user_id, &team_id, &alias];
    let client = pool.get().await.unwrap();
    client.execute(INSERT_KEY, &parameters).await.unwrap();
}

async fn insert_team(pool: &Pool, team_id: &str, members_with_roles: &str) {
    let parameters: [&(dyn ToSql + Sync); 2] = [&team_id, &members_with_roles];
    let client = pool.get().await.unwrap();
    client.execute(INSERT_TEAM, &parameters).await.unwrap();
}

async fn live_count(pool: &Pool) -> i64 {
    let client = pool.get().await.unwrap();
    client.query_one(LIVE_COUNT, &[]).await.unwrap().get(0)
}

async fn archived_count(pool: &Pool) -> i64 {
    let client = pool.get().await.unwrap();
    client.query_one(ARCHIVED_COUNT, &[]).await.unwrap().get(0)
}

async fn live_exists(pool: &Pool, token: &str) -> bool {
    let client = pool.get().await.unwrap();
    client
        .query_one(LIVE_EXISTS, &[&token])
        .await
        .unwrap()
        .get(0)
}

async fn archived_token(pool: &Pool, alias: &str) -> String {
    let client = pool.get().await.unwrap();
    client
        .query_one(ARCHIVED_TOKEN, &[&alias])
        .await
        .unwrap()
        .get(0)
}

async fn archived_actors(pool: &Pool, token: &str) -> (Option<String>, Option<String>) {
    let client = pool.get().await.unwrap();
    let row = client.query_one(ARCHIVED_ACTORS, &[&token]).await.unwrap();
    let deleted_by: Option<String> = row.get(0);
    let changed_by: Option<String> = row.get(2);
    (deleted_by, changed_by)
}

async fn set_failure(pool: &Pool, stage: Option<&str>) {
    let client = pool.get().await.unwrap();
    client.execute(CLEAR_FAILURES, &[]).await.unwrap();
    if let Some(selected) = stage {
        client.execute(INSERT_FAILURE, &[&selected]).await.unwrap();
    }
}

async fn delete_attempts(pool: &Pool) -> i64 {
    let client = pool.get().await.unwrap();
    client.query_one(DELETE_ATTEMPTS, &[]).await.unwrap().get(0)
}

async fn delete_via_postgres(
    store: &PostgresStore,
    request: &KeyRequest,
    caller: &DeleteCaller,
    changed_by: Option<&str>,
) -> Result<DeleteOutcome, KeyDeleteError> {
    let clock = SystemArchiveClock;
    let stores = RoutedStores::writer_only(Arc::new(store.clone()));
    let tables = PostgresKeyDelete {
        stores: &stores,
        clock: &clock,
    };
    let jwt = Fake::default();
    let effects = Fake::default();
    let service = KeyDeleteService {
        tables: &tables,
        jwt: &jwt,
        invalidation: &effects,
        groups: &effects,
    };
    service.delete(request, caller, changed_by).await
}

pub(super) async fn postgres_pinned_rows() {
    let (fixture, pool, store) = postgres_store(None).await;
    insert_key(&pool, "sk-pin-a", Some("owner"), None, Some("alias-a")).await;
    insert_key(&pool, "sk-pin-b", Some("owner"), None, None).await;
    insert_key(&pool, "sk-keep", Some("other"), None, None).await;
    let outcome = delete_via_postgres(
        &store,
        &keys(&["sk-pin-a", "sk-pin-b"]),
        &admin(),
        Some("actor"),
    )
    .await
    .expect("the pinned rows are deleted");
    assert_pinned_response(&outcome);
    assert_pinned_storage(&pool).await;
    pool.close();
    fixture.close_async().await.unwrap();
}

fn assert_pinned_response(outcome: &DeleteOutcome) {
    assert_eq!(
        outcome.response.deleted_keys,
        DeletedKeys::Count { deleted_keys: 2 }
    );
    assert_eq!(
        outcome.response.failed_tokens,
        vec![hashed("sk-pin-a"), hashed("sk-pin-b")]
    );
}

async fn assert_pinned_storage(pool: &Pool) {
    assert_eq!(live_count(pool).await, 1);
    assert!(live_exists(pool, &hashed("sk-keep")).await);
    assert!(!live_exists(pool, &hashed("sk-pin-a")).await);
    assert_eq!(archived_count(pool).await, 2);
    assert_eq!(archived_token(pool, "alias-a").await, hashed("sk-pin-a"));
    assert_eq!(
        archived_actors(pool, &hashed("sk-pin-a")).await,
        (Some("admin".to_owned()), Some("actor".to_owned()))
    );
}

pub(super) async fn postgres_alias_rows() {
    let (fixture, pool, store) = postgres_store(None).await;
    insert_key(&pool, "sk-alias-c", Some("owner"), None, Some("alias-c")).await;
    let request = aliases(&["alias-c"]);
    let caller = user("owner");
    let outcome = delete_via_postgres(&store, &request, &caller, Some("auditor"))
        .await
        .expect("the owner deletes the aliased key");
    assert_eq!(outcome.echo, vec!["alias-c".to_owned()]);
    assert!(!live_exists(&pool, &hashed("sk-alias-c")).await);
    assert_eq!(archived_token(&pool, "alias-c").await, hashed("sk-alias-c"));
    assert_eq!(
        archived_actors(&pool, &hashed("sk-alias-c")).await,
        (Some("owner".to_owned()), Some("auditor".to_owned()))
    );
    pool.close();
    fixture.close_async().await.unwrap();
}

pub(super) async fn postgres_team_admin_delete() {
    let (fixture, pool, store) = postgres_store(None).await;
    insert_team(&pool, "team-a", r#"[{"user_id":"boss","role":"admin"}]"#).await;
    insert_key(&pool, "sk-team", Some("owner"), Some("team-a"), None).await;
    let outcome = delete_via_postgres(&store, &keys(&["sk-team"]), &user("boss"), None)
        .await
        .expect("a team admin deletes a teammate's key");
    assert_eq!(
        outcome.response.deleted_keys,
        DeletedKeys::Tokens(vec![Some(hashed("sk-team"))])
    );
    assert!(outcome.response.failed_tokens.is_empty());
    assert!(!live_exists(&pool, &hashed("sk-team")).await);
    assert_eq!(archived_count(&pool).await, 1);
    assert_eq!(
        archived_actors(&pool, &hashed("sk-team")).await,
        (Some("boss".to_owned()), None)
    );
    pool.close();
    fixture.close_async().await.unwrap();
}

pub(super) async fn postgres_failure_effects() {
    let (fixture, pool, store) = postgres_store(Some(FAILURES)).await;
    insert_key(&pool, "sk-fail", Some("owner"), None, None).await;
    let token = hashed("sk-fail");
    assert_archive_refused(&pool, &store, &token).await;
    assert_delete_refused(&pool, &store, &token).await;
    pool.close();
    fixture.close_async().await.unwrap();
}

async fn refused_delete(pool: &Pool, store: &PostgresStore, stage: &str) -> KeyDeleteError {
    set_failure(pool, Some(stage)).await;
    delete_via_postgres(store, &keys(&["sk-fail"]), &admin(), None)
        .await
        .expect_err("the injected stage refuses the delete")
}

async fn assert_archive_refused(pool: &Pool, store: &PostgresStore, token: &str) {
    let error = refused_delete(pool, store, "archive").await;
    assert!(matches!(error, KeyDeleteError::Archive(_)));
    assert!(live_exists(pool, token).await);
    assert_eq!(archived_count(pool).await, 0);
}

async fn assert_delete_refused(pool: &Pool, store: &PostgresStore, token: &str) {
    let error = refused_delete(pool, store, "key-delete").await;
    assert!(matches!(error, KeyDeleteError::Table(_)));
    assert_eq!(delete_attempts(pool).await, 3);
    assert!(live_exists(pool, token).await);
    assert_eq!(archived_count(pool).await, 1);
}

pub(super) async fn postgres_archive_precedes_delete() {
    let (fixture, pool, store) = postgres_store(Some(FAILURES)).await;
    insert_key(&pool, "sk-order", Some("owner"), None, None).await;
    let token = hashed("sk-order");
    let outcome = delete_via_postgres(&store, &keys(&["sk-order"]), &admin(), None)
        .await
        .expect("the require-archived trigger accepts the delete");
    assert_eq!(
        outcome.response.deleted_keys,
        DeletedKeys::Count { deleted_keys: 1 }
    );
    assert!(!live_exists(&pool, &token).await);
    assert_eq!(archived_count(&pool).await, 1);
    pool.close();
    fixture.close_async().await.unwrap();
}
