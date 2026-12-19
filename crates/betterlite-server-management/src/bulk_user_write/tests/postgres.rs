#![allow(
    clippy::too_many_lines,
    reason = "a database scenario reads as one sequence of statements"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_rows::member::{Member, MemberBase, MemberRole};
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_server_base::key_fields::values::Amount;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use indexmap::IndexMap;
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::time::{sleep, timeout};
use tokio_postgres::NoTls;
use tokio_postgres::types::ToSql;

use super::support::{self, json};
use crate::bulk_user_write::assignments::assignments_by_team;
use crate::bulk_user_write::contracts::{
    PreparedUser, RowFailure, TeamAssignment, TeamWrite, UserCreateData,
};
use crate::bulk_user_write::detach::detach_failed_teams;
use crate::bulk_user_write::error::BulkWriteError;
use crate::bulk_user_write::insert::insert_users;
use crate::bulk_user_write::ports::{
    MemberBudgetResolver, NewMemberBudget, RosterTransaction, UserTableActions as _,
};
use crate::bulk_user_write::postgres::roster::PostgresTeamRoster;
use crate::bulk_user_write::postgres::user_table::PostgresUserTable;
use crate::bulk_user_write::roster::write_team;
use crate::proxy_request_contracts::user::TeamUserRole;

const SCHEMA: &str = r#"
CREATE TABLE "LiteLLM_BudgetTable" (
    "budget_id" TEXT PRIMARY KEY,
    "max_budget" DOUBLE PRECISION,
    "allowed_models" TEXT[] DEFAULT ARRAY[]::TEXT[],
    "budget_duration" TEXT,
    "budget_reset_at" TIMESTAMP(3),
    "created_by" TEXT NOT NULL DEFAULT 'fixture',
    "updated_by" TEXT NOT NULL DEFAULT 'fixture'
);
CREATE TABLE "LiteLLM_UserTable" (
    "user_id" TEXT PRIMARY KEY,
    "user_email" TEXT,
    "user_alias" TEXT,
    "user_role" TEXT,
    "team_id" TEXT,
    "max_budget" DOUBLE PRECISION,
    "spend" DOUBLE PRECISION NOT NULL DEFAULT 0.0,
    "models" TEXT[] NOT NULL DEFAULT ARRAY[]::TEXT[],
    "metadata" JSONB,
    "max_parallel_requests" INTEGER,
    "tpm_limit" BIGINT,
    "rpm_limit" BIGINT,
    "budget_duration" TEXT,
    "budget_reset_at" TIMESTAMP(3),
    "allowed_cache_controls" TEXT[] NOT NULL DEFAULT ARRAY[]::TEXT[],
    "sso_user_id" TEXT,
    "object_permission_id" TEXT,
    "teams" TEXT[] NOT NULL DEFAULT ARRAY[]::TEXT[],
    "model_max_budget" JSONB,
    "updated_at" TIMESTAMP(3)
);
CREATE TABLE "LiteLLM_TeamTable" (
    "team_id" TEXT PRIMARY KEY,
    "members_with_roles" JSONB NOT NULL DEFAULT '[]',
    "metadata" JSONB NOT NULL DEFAULT '{}',
    "default_team_member_models" TEXT[] DEFAULT ARRAY[]::TEXT[],
    "updated_at" TIMESTAMP(3) DEFAULT CURRENT_TIMESTAMP
);
CREATE TABLE "LiteLLM_TeamMembership" (
    "user_id" TEXT NOT NULL,
    "team_id" TEXT NOT NULL,
    "budget_id" TEXT REFERENCES "LiteLLM_BudgetTable"("budget_id"),
    PRIMARY KEY ("user_id", "team_id")
);
CREATE FUNCTION refuse_roster() RETURNS trigger AS $$
BEGIN
    RAISE EXCEPTION 'roster update refused';
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER refuse_roster_update BEFORE UPDATE ON "LiteLLM_TeamTable"
    FOR EACH ROW WHEN (OLD."team_id" IN ('t-roster', 't-refused'))
    EXECUTE FUNCTION refuse_roster();
CREATE FUNCTION refuse_detach() RETURNS trigger AS $$
BEGIN
    RAISE EXCEPTION 'user update refused';
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER refuse_user_update BEFORE UPDATE ON "LiteLLM_UserTable"
    FOR EACH ROW WHEN (OLD."user_id" = 'u-detach')
    EXECUTE FUNCTION refuse_detach();
"#;
const SEED_TEAM_SQL: &str = r#"INSERT INTO "LiteLLM_TeamTable" ("team_id", "members_with_roles", "metadata", "default_team_member_models") VALUES ($1, $2::text::jsonb, $3::text::jsonb, $4)"#;
const SEED_BUDGET_SQL: &str = r#"INSERT INTO "LiteLLM_BudgetTable" ("budget_id", "max_budget", "created_by", "updated_by") VALUES ($1, $2, 'seed', 'seed')"#;
const SEED_MEMBERSHIP_SQL: &str = r#"INSERT INTO "LiteLLM_TeamMembership" ("team_id", "user_id", "budget_id") VALUES ($1, $2, NULL)"#;
const TEAM_ROSTER_SQL: &str =
    r#"SELECT "members_with_roles" #>> '{}' FROM "LiteLLM_TeamTable" WHERE "team_id" = $1"#;
const MEMBERSHIPS_SQL: &str = r#"SELECT "user_id", "budget_id" FROM "LiteLLM_TeamMembership" WHERE "team_id" = $1 ORDER BY "user_id""#;
const MEMBERSHIP_COUNT_SQL: &str =
    r#"SELECT count(*) FROM "LiteLLM_TeamMembership" WHERE "team_id" = $1"#;
const BUDGET_COUNT_SQL: &str =
    r#"SELECT count(*) FROM "LiteLLM_BudgetTable" WHERE "max_budget" = $1"#;
const BUDGET_FIELDS_SQL: &str = r#"SELECT "max_budget", "allowed_models", "created_by", "updated_by" FROM "LiteLLM_BudgetTable" WHERE "budget_id" = $1"#;
const CREATED_BUDGET_SQL: &str =
    r#"SELECT "budget_id" FROM "LiteLLM_BudgetTable" WHERE "max_budget" = $1"#;
const USER_TEAMS_SQL: &str = r#"SELECT "teams" FROM "LiteLLM_UserTable" WHERE "user_id" = $1"#;
const USER_VALUES_SQL: &str = r#"SELECT "user_email", "user_alias", "user_role", "max_budget", "spend", "models", "metadata"::TEXT, "budget_reset_at"::TEXT, "allowed_cache_controls", "teams", "model_max_budget"::TEXT FROM "LiteLLM_UserTable" WHERE "user_id" = $1"#;
const WRITE_ROSTER_SQL: &str = r#"UPDATE "LiteLLM_TeamTable" SET "members_with_roles" = to_jsonb($2::TEXT) WHERE "team_id" = $1"#;
const ADVISORY_LOCK_SQL: &str = "SELECT pg_advisory_lock(hashtext($1))";
const ADVISORY_UNLOCK_SQL: &str = "SELECT pg_advisory_unlock(hashtext($1))";
const WAITING_ADVISORY_SQL: &str = "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND NOT granted AND database = (SELECT oid FROM pg_database WHERE datname = current_database())";

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn database() -> (PostgresFixture, Pool) {
    let url = Environment::parse_from(["bulk-user-write-tests"])
        .url
        .filter(|url| !url.is_empty())
        .map(SecretString::from);
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), vec![SCHEMA.to_owned()])
        .resolve()
        .await
        .expect("the database fixture");
    let manager = Manager::new(
        fixture
            .options
            .url
            .expose_secret()
            .parse()
            .expect("the database url"),
        NoTls,
    );
    let pool = Pool::builder(manager)
        .max_size(4)
        .build()
        .expect("the database pool");
    (fixture, pool)
}

async fn close(fixture: PostgresFixture, pool: Pool) {
    pool.close();
    fixture.close_async().await.expect("the fixture cleanup");
}

async fn execute(pool: &Pool, statement: &str, parameters: &[&(dyn ToSql + Sync)]) {
    let client = pool.get().await.expect("a fixture connection");
    client
        .execute(statement, parameters)
        .await
        .expect("the fixture statement");
}

async fn seed_team(pool: &Pool, team_id: &str, members: &str, metadata: &str, models: &[String]) {
    let parameters: [&(dyn ToSql + Sync); 4] = [&team_id, &members, &metadata, &models];
    execute(pool, SEED_TEAM_SQL, &parameters).await;
}

async fn seed_budget(pool: &Pool, budget_id: &str, max_budget: f64) {
    let parameters: [&(dyn ToSql + Sync); 2] = [&budget_id, &max_budget];
    execute(pool, SEED_BUDGET_SQL, &parameters).await;
}

async fn scalar_i64(pool: &Pool, statement: &str, parameter: &str) -> i64 {
    let client = pool.get().await.expect("a fixture connection");
    let row = client
        .query_one(statement, &[&parameter])
        .await
        .expect("the counted rows");
    row.get(0)
}

async fn membership_count(pool: &Pool, team_id: &str) -> i64 {
    scalar_i64(pool, MEMBERSHIP_COUNT_SQL, team_id).await
}

async fn membership_budgets(pool: &Pool, team_id: &str) -> Vec<(String, Option<String>)> {
    let client = pool.get().await.expect("a fixture connection");
    let rows = client
        .query(MEMBERSHIPS_SQL, &[&team_id])
        .await
        .expect("the membership rows");
    rows.iter().map(|row| (row.get(0), row.get(1))).collect()
}

async fn roster(pool: &Pool, team_id: &str) -> Vec<Member> {
    let client = pool.get().await.expect("a fixture connection");
    let row = client
        .query_one(TEAM_ROSTER_SQL, &[&team_id])
        .await
        .expect("the team row");
    let text: String = row.get(0);
    serde_json::from_str(&text).expect("the stored roster")
}

async fn user_teams(pool: &Pool, user_id: &str) -> Vec<String> {
    let client = pool.get().await.expect("a fixture connection");
    let row = client
        .query_one(USER_TEAMS_SQL, &[&user_id])
        .await
        .expect("the user row");
    row.get(0)
}

async fn budget_fields(pool: &Pool, budget_id: &str) -> (f64, Vec<String>, String, String) {
    let client = pool.get().await.expect("a fixture connection");
    let row = client
        .query_one(BUDGET_FIELDS_SQL, &[&budget_id])
        .await
        .expect("the budget row");
    (row.get(0), row.get(1), row.get(2), row.get(3))
}

struct PinnedUser {
    email: Option<String>,
    alias: Option<String>,
    role: Option<String>,
    cap: Option<f64>,
    used: f64,
    models: Vec<String>,
    metadata: Option<String>,
    budget_reset_at: Option<String>,
    allowed_cache_controls: Vec<String>,
    teams: Vec<String>,
    model_max_budget: Option<String>,
}

async fn pinned_user(pool: &Pool, user_id: &str) -> PinnedUser {
    let client = pool.get().await.expect("a fixture connection");
    let row = client
        .query_one(USER_VALUES_SQL, &[&user_id])
        .await
        .expect("the user row");
    PinnedUser {
        email: row.get(0),
        alias: row.get(1),
        role: row.get(2),
        cap: row.get(3),
        used: row.get(4),
        models: row.get(5),
        metadata: row.get(6),
        budget_reset_at: row.get(7),
        allowed_cache_controls: row.get(8),
        teams: row.get(9),
        model_max_budget: row.get(10),
    }
}

fn amount_data(amount: Amount) -> JsonData {
    let value = serde_json::to_value(amount).expect("an amount as JSON");
    serde_json::from_value(value).expect("a structured amount")
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RecordedRequest {
    max_budget: Option<Amount>,
    allowed_models: Option<Vec<String>>,
    budget_duration: Option<String>,
    default_team_budget_id: Option<String>,
}

struct DatabaseBudgets {
    recorded: Mutex<Vec<RecordedRequest>>,
}

impl DatabaseBudgets {
    fn new() -> Self {
        Self {
            recorded: Mutex::new(Vec::new()),
        }
    }

    fn recorded(&self) -> Vec<RecordedRequest> {
        self.entries().clone()
    }

    fn entries(&self) -> MutexGuard<'_, Vec<RecordedRequest>> {
        self.recorded.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

// B862's _resolve_member_budget_id: a per-member cap creates its row, otherwise the team default is looked up
#[async_trait]
impl MemberBudgetResolver for DatabaseBudgets {
    async fn resolve(
        &self,
        transaction: &dyn RosterTransaction,
        request: &NewMemberBudget<'_>,
    ) -> Result<Option<String>, BulkWriteError> {
        self.entries().push(RecordedRequest {
            max_budget: request.max_budget_in_team,
            allowed_models: request.allowed_models.map(<[String]>::to_vec),
            budget_duration: request.budget_duration.map(str::to_owned),
            default_team_budget_id: request.default_team_budget_id.map(str::to_owned),
        });
        if let Some(amount) = request.max_budget_in_team {
            let mut data = BTreeMap::new();
            data.insert("max_budget".to_owned(), amount_data(amount));
            if let Some(models) = request.allowed_models {
                data.insert(
                    "allowed_models".to_owned(),
                    JsonData::Array(models.iter().cloned().map(JsonData::String).collect()),
                );
            }
            data.insert(
                "created_by".to_owned(),
                JsonData::String("b1201".to_owned()),
            );
            data.insert(
                "updated_by".to_owned(),
                JsonData::String("b1201".to_owned()),
            );
            let row = transaction.create_budget(&data).await?;
            return Ok(Some(row.budget_id));
        }
        let Some(default_id) = request.default_team_budget_id else {
            return Ok(None);
        };
        Ok(transaction
            .find_budget(default_id)
            .await?
            .map(|row| row.budget_id))
    }
}

// a budget id no row backs: the membership foreign key refuses the insert
struct FailingBudgets;

#[async_trait]
impl MemberBudgetResolver for FailingBudgets {
    async fn resolve(
        &self,
        _transaction: &dyn RosterTransaction,
        _request: &NewMemberBudget<'_>,
    ) -> Result<Option<String>, BulkWriteError> {
        Ok(Some("b-missing".to_owned()))
    }
}

fn assignment(
    user_id: &str,
    email: Option<&str>,
    role: TeamUserRole,
    cap: Option<Amount>,
) -> TeamAssignment {
    TeamAssignment {
        user_id: user_id.to_owned(),
        user_email: email.map(str::to_owned),
        role,
        max_budget_in_team: cap,
    }
}

fn store(pool: &Pool) -> PostgresStore {
    PostgresStore {
        pool: Some(pool.clone()),
    }
}

async fn seed_pinned_rows(pool: &Pool) {
    seed_team(
        pool,
        "t1",
        r#"[{"user_id":"u0","role":"admin","user_email":"u0@example.com"}]"#,
        "{}",
        &[],
    )
    .await;
    seed_team(pool, "t2", "[]", "{}", &[]).await;
    seed_team(
        pool,
        "t3",
        "[]",
        r#"{"team_member_budget_id":"b-existing"}"#,
        &["gpt-4".to_owned()],
    )
    .await;
    seed_team(pool, "t-locked", "[]", "{}", &[]).await;
    seed_team(pool, "t-dup", "[]", "{}", &[]).await;
    seed_budget(pool, "b-existing", 1.0).await;
    let parameters: [&(dyn ToSql + Sync); 2] = [&"t-dup", &"u-dup"];
    execute(pool, SEED_MEMBERSHIP_SQL, &parameters).await;
}

async fn seed_failure_teams(pool: &Pool) {
    seed_team(pool, "t-fk", "[]", "{}", &[]).await;
    seed_team(pool, "t-roster", "[]", "{}", &[]).await;
    seed_team(pool, "t-detach", "[]", "{}", &[]).await;
    seed_team(pool, "t-refused", "[]", "{}", &[]).await;
}

async fn insert_pinned_users(pool: &Pool) -> Vec<PreparedUser> {
    let users = PostgresUserTable { store: store(pool) };
    let fixture = support::fixture();
    let pinned = support::row(json!({
        "user_id": "u1",
        "user_email": "u1@example.com",
        "user_alias": "alias",
        "user_role": "internal_user",
        "team_id": "t1",
        "max_budget": 12.5,
        "spend": 3.5,
        "models": ["gpt-4"],
        "metadata": {"pinned": true},
        "max_parallel_requests": 4,
        "tpm_limit": 5,
        "rpm_limit": 6,
        "budget_duration": "2d",
        "allowed_cache_controls": ["cooldown"],
        "sso_user_id": "sso-u1",
        "object_permission_id": "op-u1",
        "model_max_budget": {"gpt-4": 9.5}
    }));
    let prepared = vec![
        support::prepared(
            pinned,
            0,
            vec![
                support::request_team("t1", TeamUserRole::User),
                support::request_team("t2", TeamUserRole::Admin),
            ],
        ),
        support::prepared(
            support::blank("u2"),
            1,
            vec![
                support::request_team("t1", TeamUserRole::User),
                support::request_team("t2", TeamUserRole::User),
            ],
        ),
    ];
    let fold = support::CallbackFold { fallback: true };
    let (created, failures) = insert_users(&users, &prepared, fixture.clock(), &fold)
        .await
        .expect("the users land");
    assert!(failures.is_empty());
    assert_eq!(created.len(), 2);
    created
}

async fn assert_pinned_users(pool: &Pool) {
    assert_pinned_profile(pool).await;
    assert_pinned_defaults(pool).await;
}

async fn assert_pinned_profile(pool: &Pool) {
    let stored = pinned_user(pool, "u1").await;
    assert_eq!(stored.email, Some("u1@example.com".to_owned()));
    assert_eq!(stored.alias, Some("alias".to_owned()));
    assert_eq!(stored.role, Some("internal_user".to_owned()));
    assert_eq!(stored.cap, Some(12.5_f64));
    assert_eq!(stored.used.to_bits(), 3.5_f64.to_bits());
    assert_eq!(stored.models, vec!["gpt-4".to_owned()]);
    assert_eq!(stored.metadata, Some(r#""{\"pinned\":true}""#.to_owned()));
    assert_eq!(
        stored.budget_reset_at,
        Some("2026-05-03 00:00:00".to_owned())
    );
    assert_eq!(stored.allowed_cache_controls, vec!["cooldown".to_owned()]);
    assert_eq!(stored.teams, vec!["t1".to_owned(), "t2".to_owned()]);
    assert_eq!(
        stored.model_max_budget,
        Some(r#""{\"gpt-4\":9.5}""#.to_owned())
    );
}

async fn assert_pinned_defaults(pool: &Pool) {
    let defaults = pinned_user(pool, "u2").await;
    assert_eq!(defaults.used.to_bits(), 0.0_f64.to_bits());
    assert_eq!(defaults.budget_reset_at, None);
    assert_eq!(defaults.metadata, Some(r#""null""#.to_owned()));
    assert_eq!(defaults.model_max_budget, Some(r#""{}""#.to_owned()));
    assert!(defaults.models.is_empty());
}

async fn roster_write(
    session: &PostgresTeamRoster,
    team: &LiteLLMTeamTable,
    members: &[TeamAssignment],
) -> TeamWrite {
    let written = write_team(session, team, members, &DatabaseBudgets::new()).await;
    assert!(written.failed.is_empty());
    written
}

async fn pinned_rosters(pool: &Pool, created: &[PreparedUser]) {
    let session = PostgresTeamRoster { store: store(pool) };
    let grouped = assignments_by_team(created);
    let mut first_members = grouped["t1"].clone();
    first_members.push(assignment(
        "u0",
        Some("u0@example.com"),
        TeamUserRole::User,
        None,
    ));
    let mut second_members = grouped["t2"].clone();
    second_members.push(grouped["t2"][1].clone());
    pinned_t1_write(pool, &session, &first_members).await;
    pinned_t2_write(pool, &session, &second_members).await;
    pinned_capped_write(pool, &session).await;
}

// t1 first takes two new members after the seeded u0, then rewrites with every member already present
async fn pinned_t1_write(pool: &Pool, session: &PostgresTeamRoster, members: &[TeamAssignment]) {
    let seeded = support::team("t1", &[("u0", MemberRole::Admin)]);
    let first = roster_write(session, &seeded, members).await;
    let existing = Member {
        base: MemberBase {
            user_id: Some("u0".to_owned()),
            user_email: Some("u0@example.com".to_owned()),
        },
        role: MemberRole::Admin,
    };
    assert_eq!(
        first.after,
        vec![
            existing,
            support::member_with("u1", Some("u1@example.com"), MemberRole::User),
            support::member("u2", MemberRole::User),
        ]
    );
    let submitted = BTreeSet::from(["u0".to_owned(), "u1".to_owned(), "u2".to_owned()]);
    assert_eq!(first.added, submitted);
    assert_eq!(roster(pool, "t1").await, first.after);
    assert_eq!(
        membership_budgets(pool, "t1").await,
        vec![("u1".to_owned(), None), ("u2".to_owned(), None)]
    );
    let repeat = roster_write(session, &seeded, members).await;
    assert_eq!(repeat.after, first.after);
    assert_eq!(repeat.added, submitted);
    assert_eq!(roster(pool, "t1").await, first.after);
    assert_eq!(membership_count(pool, "t1").await, 2);
}

// the same new assignment submitted twice is appended twice, while the membership insert keeps one row
async fn pinned_t2_write(pool: &Pool, session: &PostgresTeamRoster, members: &[TeamAssignment]) {
    let second = roster_write(session, &support::team("t2", &[]), members).await;
    assert_eq!(
        second.after,
        vec![
            support::member_with("u1", Some("u1@example.com"), MemberRole::Admin),
            support::member("u2", MemberRole::User),
            support::member("u2", MemberRole::User),
        ]
    );
    assert_eq!(roster(pool, "t2").await, second.after);
    assert_eq!(
        membership_budgets(pool, "t2").await,
        vec![("u1".to_owned(), None), ("u2".to_owned(), None)]
    );
}

async fn pinned_capped_write(pool: &Pool, session: &PostgresTeamRoster) {
    let capped = DatabaseBudgets::new();
    let team = support::team_with(
        "t3",
        json!({"team_member_budget_id": "b-existing"}),
        Some(vec!["gpt-4".to_owned()]),
    );
    let third = write_team(
        session,
        &team,
        &[
            assignment(
                "u4",
                None,
                TeamUserRole::User,
                Some(Amount(Decimal::new(5, 0))),
            ),
            assignment("u5", None, TeamUserRole::User, None),
        ],
        &capped,
    )
    .await;
    assert!(third.failed.is_empty());
    let expected = RecordedRequest {
        max_budget: None,
        allowed_models: Some(vec!["gpt-4".to_owned()]),
        budget_duration: None,
        default_team_budget_id: Some("b-existing".to_owned()),
    };
    assert_eq!(
        capped.recorded(),
        vec![
            RecordedRequest {
                max_budget: Some(Amount(Decimal::new(5, 0))),
                ..expected.clone()
            },
            expected,
        ]
    );
    let created_budget = created_budget_id(pool).await;
    assert_capped_persisted(pool, &created_budget, &third.after).await;
}

async fn created_budget_id(pool: &Pool) -> String {
    let client = pool.get().await.expect("a fixture connection");
    let row = client
        .query_one(CREATED_BUDGET_SQL, &[&5.0_f64])
        .await
        .expect("the created budget");
    row.get(0)
}

async fn assert_capped_persisted(pool: &Pool, created_budget: &str, after: &[Member]) {
    assert_eq!(
        budget_fields(pool, created_budget).await,
        (
            5.0_f64,
            vec!["gpt-4".to_owned()],
            "b1201".to_owned(),
            "b1201".to_owned()
        )
    );
    assert_eq!(
        membership_budgets(pool, "t3").await,
        vec![
            ("u4".to_owned(), Some(created_budget.to_owned())),
            ("u5".to_owned(), Some("b-existing".to_owned())),
        ]
    );
    assert_eq!(roster(pool, "t3").await, after);
}

async fn wait_for_waiting_advisory(pool: &Pool) {
    for _ in 0..600_usize {
        let client = pool.get().await.expect("a lock probe connection");
        let row = client
            .query_one(WAITING_ADVISORY_SQL, &[])
            .await
            .expect("the lock view");
        let waiting: i64 = row.get(0);
        drop(client);
        if waiting > 0 {
            return;
        }
        sleep(Duration::from_millis(10)).await;
    }
    panic!("the roster write never waited for the team lock");
}

async fn pinned_lock_order(pool: &Pool) {
    let session = PostgresTeamRoster { store: store(pool) };
    let holder = pool.get().await.expect("the lock holder connection");
    holder
        .query(ADVISORY_LOCK_SQL, &[&"t-locked"])
        .await
        .expect("the held team lock");
    let team = support::team("t-locked", &[]);
    let members = [assignment("u9", None, TeamUserRole::User, None)];
    let budgets = DatabaseBudgets::new();
    let writer = write_team(&session, &team, &members, &budgets);
    let probe = async {
        wait_for_waiting_advisory(pool).await;
        let mutator = pool.get().await.expect("the roster mutator connection");
        mutator
            .execute(
                WRITE_ROSTER_SQL,
                &[
                    &"t-locked",
                    &r#"[{"user_id":"u8","role":"user"}]"#.to_owned(),
                ],
            )
            .await
            .expect("the competing roster write");
        drop(mutator);
        holder
            .query(ADVISORY_UNLOCK_SQL, &[&"t-locked"])
            .await
            .expect("the released team lock");
    };
    let joined = async move { tokio::join!(writer, probe) };
    let written = timeout(Duration::from_secs(10), joined)
        .await
        .expect("the locked roster write finishes")
        .0;
    drop(holder);
    assert!(written.failed.is_empty());
    assert_eq!(
        written.after,
        vec![
            support::member("u8", MemberRole::User),
            support::member("u9", MemberRole::User),
        ]
    );
    assert_eq!(roster(pool, "t-locked").await, written.after);
}

async fn foreign_key_failure(pool: &Pool) {
    let session = PostgresTeamRoster { store: store(pool) };
    let written = write_team(
        &session,
        &support::team("t-fk", &[]),
        &[
            assignment("u6", None, TeamUserRole::User, None),
            assignment("u7", None, TeamUserRole::User, None),
        ],
        &FailingBudgets,
    )
    .await;
    assert!(written.added.is_empty());
    assert!(written.after.is_empty());
    assert_eq!(written.failed.len(), 2);
    assert!(
        written
            .failed
            .values()
            .all(|message| message.starts_with("Failed to add user to team t-fk: "))
    );
    assert_eq!(membership_count(pool, "t-fk").await, 0);
    assert!(roster(pool, "t-fk").await.is_empty());
}

async fn missing_team(pool: &Pool) {
    let session = PostgresTeamRoster { store: store(pool) };
    let written = write_team(
        &session,
        &support::team("t-missing", &[]),
        &[assignment("u-missing", None, TeamUserRole::User, None)],
        &DatabaseBudgets::new(),
    )
    .await;
    assert!(written.added.is_empty());
    assert!(written.after.is_empty());
    assert_eq!(
        written.failed.get("u-missing").map(String::as_str),
        Some("Failed to add user to team t-missing: Team id=t-missing does not exist")
    );
}

async fn roster_rollback(pool: &Pool) {
    let session = PostgresTeamRoster { store: store(pool) };
    let budgets = DatabaseBudgets::new();
    let written = write_team(
        &session,
        &support::team("t-roster", &[]),
        &[
            assignment(
                "u-r1",
                None,
                TeamUserRole::User,
                Some(Amount(Decimal::new(2, 0))),
            ),
            assignment("u-r2", None, TeamUserRole::User, None),
        ],
        &budgets,
    )
    .await;
    assert_eq!(written.failed.len(), 2);
    assert_eq!(budgets.recorded().len(), 2);
    let count_client = pool.get().await.expect("a fixture connection");
    let count_row = count_client
        .query_one(BUDGET_COUNT_SQL, &[&2.0_f64])
        .await
        .expect("the budget count");
    let budget_total: i64 = count_row.get(0);
    assert_eq!(budget_total, 0);
    assert_eq!(membership_count(pool, "t-roster").await, 0);
    assert!(roster(pool, "t-roster").await.is_empty());
}

async fn detach_keeps_stale_teams(pool: &Pool) {
    let users = PostgresUserTable { store: store(pool) };
    let fixture = support::fixture();
    let prepared = vec![
        support::prepared(
            support::blank("u-detach"),
            0,
            vec![
                support::request_team("t-detach", TeamUserRole::User),
                support::request_team("t-refused", TeamUserRole::User),
            ],
        ),
        support::prepared(
            support::blank("u-keep"),
            1,
            vec![
                support::request_team("t-detach", TeamUserRole::User),
                support::request_team("t-refused", TeamUserRole::User),
            ],
        ),
    ];
    let fold = support::FixedFold {
        log: support::EventLog::default(),
        output: "null".to_owned(),
    };
    let (created, failures) = insert_users(&users, &prepared, fixture.clock(), &fold)
        .await
        .expect("the detach users land");
    assert!(failures.is_empty());
    let grouped = assignments_by_team(&created);
    let session = PostgresTeamRoster { store: store(pool) };
    let mut writes = IndexMap::new();
    let detached = write_team(
        &session,
        &support::team("t-detach", &[]),
        &grouped["t-detach"],
        &DatabaseBudgets::new(),
    )
    .await;
    assert!(detached.failed.is_empty());
    writes.insert("t-detach".to_owned(), detached);
    let refused = write_team(
        &session,
        &support::team("t-refused", &[]),
        &grouped["t-refused"],
        &DatabaseBudgets::new(),
    )
    .await;
    assert_eq!(refused.failed.len(), 2);
    writes.insert("t-refused".to_owned(), refused);
    let (guard, log) = support::capture_log();
    detach_failed_teams(&users, &created, &writes)
        .await
        .expect("the detach is best effort");
    drop(guard);
    let text = support::logged_text(&log);
    assert_stale_teams(pool, &text).await;
}

async fn assert_stale_teams(pool: &Pool, log_text: &str) {
    assert_eq!(
        user_teams(pool, "u-detach").await,
        vec!["t-detach".to_owned(), "t-refused".to_owned()]
    );
    assert_eq!(
        user_teams(pool, "u-keep").await,
        vec!["t-detach".to_owned()]
    );
    assert!(log_text.contains("could not detach failed teams from user"));
    assert_eq!(membership_count(pool, "t-detach").await, 2);
    assert_eq!(membership_count(pool, "t-refused").await, 0);
}

async fn duplicate_membership(pool: &Pool) {
    let session = PostgresTeamRoster { store: store(pool) };
    let written = write_team(
        &session,
        &support::team("t-dup", &[]),
        &[assignment("u-dup", None, TeamUserRole::User, None)],
        &DatabaseBudgets::new(),
    )
    .await;
    assert!(written.failed.is_empty());
    assert!(written.added.contains("u-dup"));
    assert_eq!(
        roster(pool, "t-dup").await,
        vec![support::member("u-dup", MemberRole::User)]
    );
    assert_eq!(membership_count(pool, "t-dup").await, 1);
    assert_eq!(
        membership_budgets(pool, "t-dup").await,
        vec![("u-dup".to_owned(), None)]
    );
}

async fn single_create(pool: &Pool) {
    let users = PostgresUserTable { store: store(pool) };
    let payload = UserCreateData {
        user_id: "u-single".to_owned(),
        user_email: Some("single@example.com".to_owned()),
        user_alias: None,
        user_role: None,
        team_id: None,
        max_budget: None,
        spend: Amount(Decimal::ZERO),
        models: Vec::new(),
        metadata: "null".to_owned(),
        max_parallel_requests: None,
        tpm_limit: None,
        rpm_limit: None,
        budget_duration: None,
        budget_reset_at: None,
        allowed_cache_controls: Vec::new(),
        sso_user_id: None,
        object_permission_id: None,
        teams: Vec::new(),
        model_max_budget: "{}".to_owned(),
    };
    users.create(&payload).await.expect("the single row insert");
    let landed = users
        .find_user_ids(&["u-single".to_owned()])
        .await
        .expect("the single row readback");
    assert_eq!(landed, BTreeSet::from(["u-single".to_owned()]));
}

async fn duplicate_conflict(pool: &Pool) {
    let users = PostgresUserTable { store: store(pool) };
    let fixture = support::fixture();
    let prepared = vec![support::prepared(support::blank("u-keep"), 0, vec![])];
    let fold = support::FixedFold {
        log: support::EventLog::default(),
        output: "null".to_owned(),
    };
    let (created, failures) = insert_users(&users, &prepared, fixture.clock(), &fold)
        .await
        .expect("the duplicate insert answers");
    assert!(created.is_empty());
    assert_eq!(
        failures,
        vec![RowFailure {
            index: 0,
            user_id: Some("u-keep".to_owned()),
            user_email: None,
            error: "User id=u-keep already exists".to_owned(),
        }]
    );
}

pub(super) async fn pinned_rows() {
    let (fixture, pool) = database().await;
    seed_pinned_rows(&pool).await;
    let created = insert_pinned_users(&pool).await;
    assert_pinned_users(&pool).await;
    pinned_rosters(&pool, &created).await;
    pinned_lock_order(&pool).await;
    duplicate_membership(&pool).await;
    close(fixture, pool).await;
}

pub(super) async fn failure_effects() {
    let (fixture, pool) = database().await;
    seed_pinned_rows(&pool).await;
    seed_failure_teams(&pool).await;
    foreign_key_failure(&pool).await;
    single_create(&pool).await;
    missing_team(&pool).await;
    roster_rollback(&pool).await;
    detach_keeps_stale_teams(&pool).await;
    duplicate_conflict(&pool).await;
    close(fixture, pool).await;
}
