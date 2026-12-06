use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_repository::decoder::TeamRecord;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::sql::BASELINE;
use chrono::{DateTime, Utc};
use clap::Parser;
use deadpool_postgres::{Client, Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;
use tokio_postgres::types::ToSql;

use crate::team_models::error::TeamModelsError;
use crate::team_models::service::{append_team_models, team_model_add, team_model_delete};
use crate::team_models::store::{PostgresTeamModels, TeamModelStore, TeamModelStoreError};

use super::support::{FakeCache, access, proxy_admin};

// the columns the pinned schema declares beyond B860's minimal baseline
const TEAM_MODEL_COLUMNS: &str = r#"
ALTER TABLE "LiteLLM_TeamTable"
    ADD COLUMN IF NOT EXISTS "soft_budget" DOUBLE PRECISION,
    ADD COLUMN IF NOT EXISTS "tpd_limit" BIGINT,
    ADD COLUMN IF NOT EXISTS "router_settings" JSONB,
    ADD COLUMN IF NOT EXISTS "team_member_permissions" TEXT[],
    ADD COLUMN IF NOT EXISTS "access_group_ids" TEXT[],
    ADD COLUMN IF NOT EXISTS "policies" TEXT[],
    ADD COLUMN IF NOT EXISTS "default_team_member_models" TEXT[],
    ADD COLUMN IF NOT EXISTS "budget_limits" JSONB,
    ADD COLUMN IF NOT EXISTS "allow_team_guardrail_config" BOOLEAN,
    ADD COLUMN IF NOT EXISTS "object_permission_id" TEXT;
CREATE TABLE IF NOT EXISTS "LiteLLM_ObjectPermissionTable" (
    "object_permission_id" TEXT NOT NULL PRIMARY KEY
);
"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn database() -> (PostgresFixture, Pool) {
    let url = Environment::parse_from(["team-models-tests"])
        .url
        .map(SecretString::from);
    let fixture = PostgresFixture::provision_with_statements(
        url.as_ref(),
        vec![BASELINE.to_owned(), TEAM_MODEL_COLUMNS.to_owned()],
    )
    .resolve()
    .await
    .unwrap();
    let manager = Manager::new(fixture.options.url.expose_secret().parse().unwrap(), NoTls);
    let pool = Pool::builder(manager).max_size(4).build().unwrap();
    (fixture, pool)
}

fn store(pool: &Pool) -> PostgresStore {
    PostgresStore {
        pool: Some(pool.clone()),
    }
}

async fn close(fixture: PostgresFixture, pool: Pool) {
    pool.close();
    fixture.close_async().await.unwrap();
}

async fn insert_team(
    client: &Client,
    team_id: &str,
    models: Option<&[&str]>,
    model_id: Option<i32>,
    object_permission_id: Option<&str>,
) {
    let parameters: [&(dyn ToSql + Sync); 4] =
        [&team_id, &models, &model_id, &object_permission_id];
    client
        .execute(
            r#"INSERT INTO "LiteLLM_TeamTable"
                ("team_id", "models", "admins", "members", "members_with_roles", "model_id", "object_permission_id")
                VALUES ($1, $2, '{}'::text[], '{}'::text[], '[]'::jsonb, $3, $4)"#,
            &parameters,
        )
        .await
        .unwrap();
}

async fn seed_relations(pool: &Pool) {
    let client = pool.get().await.unwrap();
    client
        .execute(
            r#"INSERT INTO "LiteLLM_ModelTable" ("id", "aliases", "created_by", "updated_by")
                VALUES (7, '{}'::jsonb, 'creator', 'editor')"#,
            &[],
        )
        .await
        .unwrap();
    client
        .execute(
            r#"INSERT INTO "LiteLLM_ObjectPermissionTable" ("object_permission_id") VALUES ('op-1')"#,
            &[],
        )
        .await
        .unwrap();
    insert_team(&client, "team-1", Some(&["a"]), Some(7_i32), Some("op-1")).await;
    drop(client);
}

async fn stored_models(client: &Client, team_id: &str) -> Option<Vec<String>> {
    let rows = client
        .query_opt(
            r#"SELECT models FROM "LiteLLM_TeamTable" WHERE team_id = $1"#,
            &[&team_id],
        )
        .await
        .unwrap();
    rows.and_then(|row| row.get::<_, Option<Vec<String>>>(0))
}

fn sorted(mut models: Vec<String>) -> Vec<String> {
    models.sort();
    models
}

#[tokio::test]
async fn concurrent_appends() {
    let (fixture, pool) = database().await;
    let pg = store(&pool);
    let client = pool.get().await.unwrap();
    insert_team(&client, "team-1", Some(&["existing"]), None, None).await;
    drop(client);
    let team_models = PostgresTeamModels { store: &pg };
    let cache = FakeCache::working();
    let first = strings(&["alpha"]);
    let second = strings(&["beta"]);
    let (left, right) = tokio::join!(
        append_team_models(&team_models, &cache, "team-1", &first, Utc::now()),
        append_team_models(&team_models, &cache, "team-1", &second, Utc::now()),
    );
    left.unwrap();
    right.unwrap();
    let reader = pool.get().await.unwrap();
    let found = stored_models(&reader, "team-1").await.unwrap();
    assert_eq!(sorted(found), strings(&["alpha", "beta", "existing"]));
    drop(reader);
    close(fixture, pool).await;
}

#[tokio::test]
async fn writer_refresh_relations() {
    let (fixture, pool) = database().await;
    let pg = store(&pool);
    seed_relations(&pool).await;
    let team_models = PostgresTeamModels { store: &pg };
    let cache = FakeCache::working();
    let team = team_model_add(
        Some(&team_models),
        Some(&access(None)),
        &cache,
        &proxy_admin(),
        &super::request(&["b"]),
    )
    .await
    .unwrap();
    assert_eq!(
        sorted(team.fields.base.models.clone()),
        strings(&["a", "b"])
    );
    assert!(team.fields.litellm_model_table.is_some());
    assert!(team.fields.object_permission.is_some());
    let seen = cache.seen().unwrap();
    assert!(seen.litellm_model_table);
    assert!(seen.object_permission);
    assert_eq!(sorted(seen.models), strings(&["a", "b"]));
    let client = pool.get().await.unwrap();
    let row = client
        .query_one(
            r#"SELECT "model_id", "object_permission_id" FROM "LiteLLM_TeamTable" WHERE "team_id" = $1"#,
            &[&"team-1"],
        )
        .await
        .unwrap();
    let model_id: Option<i32> = row.get(0);
    let permission: Option<String> = row.get(1);
    assert_eq!(model_id, Some(7_i32));
    assert_eq!(permission.as_deref(), Some("op-1"));
    drop(client);
    close(fixture, pool).await;
}

#[derive(Clone, Copy)]
enum Script {
    NoReread,
    RaceAppend,
}

struct ScriptedStore<'store> {
    inner: &'store PostgresTeamModels<'store>,
    script: Script,
    raced: Mutex<bool>,
}

#[async_trait]
impl TeamModelStore for ScriptedStore<'_> {
    async fn find_team(&self, team_id: &str) -> Result<Option<TeamRecord>, TeamModelStoreError> {
        let row = self.inner.find_team(team_id).await?;
        if matches!(self.script, Script::RaceAppend) {
            let first = {
                let mut raced = self.raced.lock().unwrap_or_else(PoisonError::into_inner);
                let first = !*raced;
                *raced = true;
                first
            };
            if first {
                self.inner
                    .append_models(team_id, &strings(&["late"]))
                    .await?;
            }
        }
        Ok(row)
    }

    async fn append_models(
        &self,
        team_id: &str,
        models: &[String],
    ) -> Result<(), TeamModelStoreError> {
        self.inner.append_models(team_id, models).await
    }

    async fn write(
        &self,
        team_id: &str,
        models: Option<&[String]>,
        now: DateTime<Utc>,
    ) -> Result<Option<TeamRecord>, TeamModelStoreError> {
        match self.script {
            Script::NoReread => Ok(None),
            Script::RaceAppend => self.inner.write(team_id, models, now).await,
        }
    }
}

#[tokio::test]
async fn append_partial_write() {
    let (fixture, pool) = database().await;
    let pg = store(&pool);
    let client = pool.get().await.unwrap();
    insert_team(&client, "team-1", Some(&["existing"]), None, None).await;
    drop(client);
    let team_models = PostgresTeamModels { store: &pg };
    let scripted = ScriptedStore {
        inner: &team_models,
        script: Script::NoReread,
        raced: Mutex::new(false),
    };
    let cache = FakeCache::working();
    let error = team_model_add(
        Some(&scripted),
        Some(&access(None)),
        &cache,
        &proxy_admin(),
        &super::request(&["new"]),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, TeamModelsError::TeamNotFound { .. }));
    let reader = pool.get().await.unwrap();
    let found = stored_models(&reader, "team-1").await.unwrap();
    assert_eq!(sorted(found), strings(&["existing", "new"]));
    drop(reader);
    assert!(cache.seen().is_none());
    close(fixture, pool).await;
}

#[tokio::test]
async fn delete_snapshot_race() {
    let (fixture, pool) = database().await;
    let pg = store(&pool);
    let client = pool.get().await.unwrap();
    insert_team(&client, "team-1", Some(&["a"]), None, None).await;
    drop(client);
    let team_models = PostgresTeamModels { store: &pg };
    let scripted = ScriptedStore {
        inner: &team_models,
        script: Script::RaceAppend,
        raced: Mutex::new(false),
    };
    let cache = FakeCache::working();
    let team = team_model_delete(
        Some(&scripted),
        Some(&access(None)),
        &cache,
        &proxy_admin(),
        &super::request(&["a"]),
    )
    .await
    .unwrap();
    assert!(team.fields.base.models.is_empty());
    let reader = pool.get().await.unwrap();
    let found = stored_models(&reader, "team-1").await.unwrap();
    assert!(found.is_empty());
    assert!(!found.contains(&String::from("late")));
    drop(reader);
    close(fixture, pool).await;
}

#[tokio::test]
async fn delete_all_occurrences() {
    let (fixture, pool) = database().await;
    let pg = store(&pool);
    let client = pool.get().await.unwrap();
    insert_team(&client, "team-1", Some(&["a", "b", "a", "c"]), None, None).await;
    drop(client);
    let team_models = PostgresTeamModels { store: &pg };
    let cache = FakeCache::working();
    let team = team_model_delete(
        Some(&team_models),
        Some(&access(None)),
        &cache,
        &proxy_admin(),
        &super::request(&["a"]),
    )
    .await
    .unwrap();
    assert_eq!(team.fields.base.models, strings(&["b", "c"]));
    let reader = pool.get().await.unwrap();
    assert_eq!(
        stored_models(&reader, "team-1").await.unwrap(),
        strings(&["b", "c"])
    );
    drop(reader);
    close(fixture, pool).await;
}

#[tokio::test]
async fn delete_last_grant() {
    let (fixture, pool) = database().await;
    let pg = store(&pool);
    let client = pool.get().await.unwrap();
    insert_team(&client, "team-1", Some(&["a"]), None, None).await;
    drop(client);
    let team_models = PostgresTeamModels { store: &pg };
    let cache = FakeCache::working();
    let team = team_model_delete(
        Some(&team_models),
        Some(&access(None)),
        &cache,
        &proxy_admin(),
        &super::request(&["a"]),
    )
    .await
    .unwrap();
    assert!(team.fields.base.models.is_empty());
    let reader = pool.get().await.unwrap();
    assert_eq!(
        stored_models(&reader, "team-1").await.unwrap(),
        Vec::<String>::new()
    );
    drop(reader);
    let appended = append_team_models(&team_models, &cache, "team-1", &strings(&["x"]), Utc::now())
        .await
        .unwrap();
    assert_eq!(
        sorted(appended.fields.base.models),
        strings(&["all-proxy-models", "x"])
    );
    close(fixture, pool).await;
}

fn strings(models: &[&str]) -> Vec<String> {
    models.iter().map(|model| String::from(*model)).collect()
}
