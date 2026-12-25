use std::collections::BTreeMap;
use std::iter::once;

use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use betterlite_db::key_repository::table::TokenValue;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::table_ops::columns::TeamColumn;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_server_base::key_fields::values::Amount;
use chrono::{DateTime, Utc};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

use crate::team_limits::guard::MaxBudgetGuard;
use crate::team_limits::write::{TeamWriteError, write_team_update};
use crate::team_update::steps::{columns, write};

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

const SCHEMA: &str = r#"
CREATE TABLE "LiteLLM_TeamTable" (
    team_id TEXT PRIMARY KEY,
    team_alias TEXT,
    organization_id TEXT,
    object_permission_id TEXT,
    admins TEXT[],
    members TEXT[],
    members_with_roles JSONB NOT NULL DEFAULT '{}',
    metadata JSONB NOT NULL DEFAULT '{}',
    max_budget DOUBLE PRECISION,
    soft_budget DOUBLE PRECISION,
    spend DOUBLE PRECISION NOT NULL DEFAULT 0.0,
    models TEXT[] NOT NULL DEFAULT '{}',
    max_parallel_requests BIGINT,
    tpm_limit BIGINT,
    rpm_limit BIGINT,
    tpd_limit BIGINT,
    budget_duration TEXT,
    budget_reset_at TIMESTAMP,
    blocked BOOLEAN NOT NULL DEFAULT false,
    created_at TIMESTAMP,
    updated_at TIMESTAMP,
    model_spend JSONB NOT NULL DEFAULT '{}',
    model_max_budget JSONB NOT NULL DEFAULT '{}',
    router_settings JSONB,
    team_member_permissions TEXT[],
    access_group_ids TEXT[],
    policies TEXT[],
    default_team_member_models TEXT[],
    budget_limits JSONB,
    model_id BIGINT,
    allow_team_guardrail_config BOOLEAN
);
CREATE TABLE "LiteLLM_ModelTable" (
    id BIGINT PRIMARY KEY,
    model_aliases JSONB,
    created_by TEXT NOT NULL,
    updated_by TEXT NOT NULL
);
CREATE TABLE "LiteLLM_ObjectPermissionTable" (
    object_permission_id TEXT PRIMARY KEY
);
INSERT INTO "LiteLLM_TeamTable" (team_id, team_alias, max_budget, admins, members, models) VALUES
    ('team-pinned', 'before', 100, '{}', '{}', '{}'),
    ('team-stale', 'before', 100, '{}', '{}', '{}');
"#;

async fn database() -> (PostgresFixture, Pool) {
    let url = Environment::parse_from(["team-update-tests"])
        .url
        .map(SecretString::from);
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), vec![SCHEMA.to_owned()])
        .resolve()
        .await
        .expect("the Postgres fixture starts; a refused setup fails the test");
    let manager = Manager::new(
        fixture
            .options
            .url
            .expose_secret()
            .parse()
            .expect("the fixture URL parses"),
        NoTls,
    );
    let pool = Pool::builder(manager)
        .max_size(1)
        .build()
        .expect("the pool builds");
    (fixture, pool)
}

fn store(pool: &Pool) -> PostgresStore {
    PostgresStore {
        pool: Some(pool.clone()),
    }
}

async fn close(fixture: PostgresFixture, pool: Pool) {
    pool.close();
    fixture.close_async().await.expect("the fixture closes");
}

fn instant() -> DateTime<Utc> {
    DateTime::from_timestamp(1_767_225_600, 0).expect("a fixed instant")
}

async fn alias_of(pool: &Pool, team_id: &str) -> Option<String> {
    let client = pool.get().await.expect("a connection");
    let row = client
        .query_one(
            "SELECT team_alias FROM \"LiteLLM_TeamTable\" WHERE team_id = $1",
            &[&team_id],
        )
        .await
        .expect("the stored row");
    row.get(0)
}

fn pinned_document() -> BTreeMap<String, JsonData> {
    let document = serde_json::from_str::<JsonData>(
        r#"{
            "team_alias": "pinned",
            "max_budget": 90,
            "metadata": {"owner": "alice"},
            "members_with_roles": [{"user_id": "alice", "role": "user"}],
            "router_settings": {"weights": {"gpt-4": {"dep-1": 1}}},
            "model_max_budget": {},
            "blocked": true
        }"#,
    )
    .expect("the update document");
    let JsonData::Object(kv) = document else {
        panic!("the update is an object");
    };
    write::jsonify_team_object(&kv)
}

async fn assert_stored_columns(pool: &Pool, stored: &BTreeMap<String, JsonData>) {
    let client = pool.get().await.expect("a connection");
    let row = client
        .query_one(
            "SELECT metadata::text, members_with_roles::text, router_settings::text FROM \"LiteLLM_TeamTable\" WHERE team_id = $1",
            &[&"team-pinned"],
        )
        .await
        .expect("the stored row");
    let metadata_text: String = row.get(0);
    let members_text: String = row.get(1);
    let router_text: String = row.get(2);
    let metadata: JsonData = serde_json::from_str(&metadata_text).expect("stored metadata");
    let members: JsonData = serde_json::from_str(&members_text).expect("stored members");
    let router: JsonData = serde_json::from_str(&router_text).expect("stored router");
    assert_eq!(
        metadata,
        stored.get("metadata").cloned().unwrap_or(JsonData::Null)
    );
    assert_eq!(
        members,
        stored
            .get("members_with_roles")
            .cloned()
            .unwrap_or(JsonData::Null)
    );
    assert_eq!(
        router,
        stored
            .get("router_settings")
            .cloned()
            .unwrap_or(JsonData::Null)
    );
}

pub(crate) async fn pinned_rows() -> usize {
    let (fixture, pool) = database().await;
    let store = store(&pool);
    let stored = pinned_document();
    let data = columns::team_write_values(&stored).expect("the columns encode");
    let written = write_team_update(&store, "team-pinned", &data, None, instant())
        .await
        .expect("the row writes")
        .expect("the row exists");
    assert_eq!(written.fields.base.team_alias.as_deref(), Some("pinned"));
    assert_eq!(written.fields.base.max_budget, Some(Decimal::from(90_i32)));
    assert!(written.fields.base.blocked);
    assert_eq!(
        written.fields.updated_at,
        Some(Timestamp::Naive(instant().naive_utc()))
    );
    assert_stored_columns(&pool, &stored).await;
    close(fixture, pool).await;
    6
}

pub(crate) async fn failure_effects() -> usize {
    let (fixture, pool) = database().await;
    let store = store(&pool);
    let data = once((TeamColumn::TeamAlias, TokenValue::Text("late".to_owned()))).collect();
    let stale = MaxBudgetGuard {
        expected: Some(Amount(Decimal::from(5_i32))),
    };
    let error = write_team_update(&store, "team-stale", &data, Some(&stale), instant())
        .await
        .expect_err("the stale cap refuses the write");
    assert!(matches!(error, TeamWriteError::MaxBudgetChanged));
    assert_eq!(
        alias_of(&pool, "team-stale").await.as_deref(),
        Some("before")
    );
    let missing = write_team_update(&store, "team-absent", &data, None, instant())
        .await
        .expect("an absent row is not an error");
    assert!(missing.is_none());
    let current = MaxBudgetGuard {
        expected: Some(Amount(Decimal::from(100_i32))),
    };
    let written = write_team_update(&store, "team-stale", &data, Some(&current), instant())
        .await
        .expect("the guard matches")
        .expect("the row exists");
    assert_eq!(written.fields.base.team_alias.as_deref(), Some("late"));
    close(fixture, pool).await;
    3
}
