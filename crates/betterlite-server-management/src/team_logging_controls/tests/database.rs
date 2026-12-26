#![cfg(test)]

use std::sync::Arc;

use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::sql::BASELINE;
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::audit_events::sink::AuditLogRepository as _;
use chrono::DateTime;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

use crate::audit::repository::PostgresAuditLogRepository;
use crate::team_logging_controls::store::{PostgresTeamLoggingStore, TeamLoggingStore as _};

const AUDIT_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS "LiteLLM_AuditLog" (
    "id" TEXT NOT NULL,
    "updated_at" TIMESTAMP(3) NOT NULL DEFAULT CURRENT_TIMESTAMP,
    "changed_by" TEXT NOT NULL DEFAULT '',
    "changed_by_api_key" TEXT NOT NULL DEFAULT '',
    "action" TEXT NOT NULL,
    "table_name" TEXT NOT NULL,
    "object_id" TEXT NOT NULL,
    "before_value" JSONB,
    "updated_values" JSONB,
    CONSTRAINT "LiteLLM_AuditLog_pkey" PRIMARY KEY ("id")
)
"#;

// the reread the team update performs joins the object permission relation, which the baseline predates
const OBJECT_PERMISSION: &str = r#"
ALTER TABLE "LiteLLM_TeamTable" ADD COLUMN IF NOT EXISTS "object_permission_id" TEXT;
CREATE TABLE IF NOT EXISTS "LiteLLM_ObjectPermissionTable" (
    "object_permission_id" TEXT NOT NULL,
    CONSTRAINT "LiteLLM_ObjectPermissionTable_pkey" PRIMARY KEY ("object_permission_id")
)
"#;

const INSERT_TEAM: &str = r#"INSERT INTO "LiteLLM_TeamTable"
    (team_id, team_alias, spend, members_with_roles, admins, members, models)
    VALUES ('team-1', 'Team One', 0.0, '[]'::jsonb, '{}'::TEXT[], '{}'::TEXT[], '{}'::TEXT[])"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn database() -> (PostgresFixture, Pool) {
    let url = Environment::parse_from(["team-logging-store-tests"])
        .url
        .map(SecretString::from);
    let fixture = PostgresFixture::provision_with_statements(
        url.as_ref(),
        vec![
            BASELINE.to_owned(),
            OBJECT_PERMISSION.to_owned(),
            AUDIT_SCHEMA.to_owned(),
        ],
    )
    .resolve()
    .await
    .unwrap();
    let manager = Manager::new(fixture.options.url.expose_secret().parse().unwrap(), NoTls);
    let pool = Pool::builder(manager).max_size(1).build().unwrap();
    (fixture, pool)
}

fn store(pool: &Pool) -> PostgresTeamLoggingStore {
    PostgresTeamLoggingStore {
        stores: RoutedStores::writer_only(Arc::new(PostgresStore {
            pool: Some(pool.clone()),
        })),
    }
}

fn record() -> AuditLogRecord {
    AuditLogRecord {
        id: String::from("audit-1"),
        updated_at: DateTime::parse_from_rfc3339("2024-05-06T07:08:09.123+00:00").unwrap(),
        changed_by: Some(String::from("u1")),
        changed_by_api_key: Some(SecretString::from("hashed-key")),
        action: AuditAction::Updated,
        table_name: AuditTable::Team,
        object_id: String::from("team-1"),
        before_value: None,
        updated_values: None,
    }
}

async fn close(fixture: PostgresFixture, pool: Pool) {
    pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn find_team_reads_the_row() {
    let (fixture, pool) = database().await;
    pool.get()
        .await
        .unwrap()
        .execute(INSERT_TEAM, &[])
        .await
        .unwrap();
    let team = store(&pool).find_team("team-1").await.unwrap().unwrap();
    assert_eq!(team.fields.base.team_id, "team-1");
    close(fixture, pool).await;
}

#[tokio::test]
async fn update_metadata_returns_the_written_row() {
    let (fixture, pool) = database().await;
    pool.get()
        .await
        .unwrap()
        .execute(INSERT_TEAM, &[])
        .await
        .unwrap();
    let updated = store(&pool)
        .update_metadata("team-1", r#"{"logging": []}"#)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(updated.fields.base.team_id, "team-1");
    close(fixture, pool).await;
}

#[tokio::test]
async fn audit_repository_inserts_the_team_row() {
    let (fixture, pool) = database().await;
    let repository = PostgresAuditLogRepository {
        store: PostgresStore {
            pool: Some(pool.clone()),
        },
    };
    repository.insert_audit_log(&record()).await.unwrap();
    let count = pool
        .get()
        .await
        .unwrap()
        .query_one(
            r#"SELECT count(*) FROM "LiteLLM_AuditLog" WHERE id = 'audit-1'"#,
            &[],
        )
        .await
        .unwrap();
    assert_eq!(count.get::<_, i64>(0), 1);
    close(fixture, pool).await;
}
