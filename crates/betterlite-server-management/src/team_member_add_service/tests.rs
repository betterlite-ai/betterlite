#![cfg(test)]
#![allow(
    clippy::too_many_lines,
    reason = "each name states one LiteLLM behavior and asserts it end to end"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::io::Error;
use std::slice::from_ref;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::member_row_write::Settings;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::{DbSession, PostgresStore};
use betterlite_db::team_repository::decoder::decode_team_record;
use betterlite_db::team_rows::member::{Member, MemberBase, MemberRole};
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Serialize;
use tokio::time::sleep;
use tokio_postgres::types::{FromSql, ToSql};
use tokio_postgres::{Config, NoTls};

use crate::member_request_contracts::members::{OneOrMany, TeamMemberAddRequest};
use crate::member_row_write::error::MemberRowWriteError;
use crate::member_row_write::fixtures::budgets::FakeBudget;
use crate::member_row_write::ports::{
    MemberBudgetRequest, MemberBudgetSelection, MemberTableWrites as _,
};
use crate::team_member_add_service::error::MemberAddError;
use crate::team_member_add_service::member_tables::SessionMemberTables;
use crate::team_member_add_service::{
    MEMBER_ADD_TX_TIMEOUT, TeamMemberAddDeps, add_team_members_to_team,
};

const INSERT_TEAM: &str = r#"INSERT INTO "LiteLLM_TeamTable" ("team_id", "members_with_roles", "admins", "members", "models", "updated_at") VALUES ($1, $2::text::jsonb, ARRAY[]::TEXT[], ARRAY[]::TEXT[], ARRAY[]::TEXT[], TIMESTAMP '2000-01-01 00:00:00')"#;
const INSERT_FAILURE: &str = r#"INSERT INTO test_failures ("stage") VALUES ($1)"#;
const SELECT_ROSTER: &str =
    r#"SELECT "members_with_roles"::text FROM "LiteLLM_TeamTable" WHERE "team_id" = $1"#;
const SELECT_STAMPED: &str = r#"SELECT ("updated_at" > TIMESTAMP '2001-01-01 00:00:00') FROM "LiteLLM_TeamTable" WHERE "team_id" = $1"#;
const LOCK_SQL: &str = "SELECT pg_advisory_xact_lock(hashtext($1))";
const REWRITE_ROSTER: &str =
    r#"UPDATE "LiteLLM_TeamTable" SET "members_with_roles" = $2::text::jsonb WHERE "team_id" = $1"#;
const DELETE_TEAM: &str = r#"DELETE FROM "LiteLLM_TeamTable" WHERE "team_id" = $1"#;
const COUNT_USERS: &str = r#"SELECT count(*) FROM "LiteLLM_UserTable" WHERE "user_id" = $1"#;
const COUNT_MEMBERSHIPS: &str =
    r#"SELECT count(*) FROM "LiteLLM_TeamMembership" WHERE "user_id" = $1"#;
const INSERT_USER: &str = r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "user_email", "teams") VALUES ($1, $2, ARRAY[]::TEXT[])"#;
const SELECT_TEAM_LINKED: &str =
    r#"SELECT ($1 = ANY("teams")) FROM "LiteLLM_UserTable" WHERE "user_id" = $2"#;

// the injected roster failure: a table names the failing stage and a trigger raises on every team update
const FAILURES: &str = r#"CREATE TABLE IF NOT EXISTS test_failures ("stage" TEXT NOT NULL);
CREATE OR REPLACE FUNCTION test_fail_team_write() RETURNS TRIGGER AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM test_failures WHERE "stage" = 'roster') THEN
        RAISE EXCEPTION 'injected failure at roster write';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER test_fail_team_write BEFORE UPDATE ON "LiteLLM_TeamTable" FOR EACH ROW EXECUTE FUNCTION test_fail_team_write();
CREATE OR REPLACE FUNCTION test_vanish_team() RETURNS TRIGGER AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM test_failures WHERE "stage" = 'vanish') THEN
        RETURN NULL;
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER test_vanish_team BEFORE UPDATE ON "LiteLLM_TeamTable" FOR EACH ROW EXECUTE FUNCTION test_vanish_team();"#;

#[derive(Parser)]
struct PostgresEnvironment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

fn member(user_id: Option<&str>, user_email: Option<&str>) -> Member {
    Member {
        base: MemberBase {
            user_id: user_id.map(str::to_owned),
            user_email: user_email.map(str::to_owned),
        },
        role: MemberRole::User,
    }
}

fn request(team_id: &str, members: Vec<Member>) -> TeamMemberAddRequest {
    TeamMemberAddRequest {
        member: OneOrMany::Many(members),
        team_id: team_id.to_owned(),
        max_budget_in_team: None,
        budget_duration: None,
        allowed_models: None,
    }
}

// the team row's typed source: untyped JSON is not allowed outside a passthrough
#[derive(Serialize)]
struct TeamJson<'team> {
    team_id: &'team str,
    members_with_roles: &'team [Member],
}

fn team(team_id: &str, roster: &[Member]) -> LiteLLMTeamTable {
    let source = TeamJson {
        team_id,
        members_with_roles: roster,
    };
    let value = serde_json::to_value(source).expect("the team json");
    serde_json::from_value(value).expect("a decodable team row")
}

fn caller() -> UserAPIKeyAuth {
    let mut fields = BTreeMap::new();
    fields.insert(
        "user_id".to_owned(),
        JsonData::String("test-admin".to_owned()),
    );
    fields.insert(
        "user_role".to_owned(),
        JsonData::String("proxy_admin".to_owned()),
    );
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the caller")
}

async fn roster_text(harness: &Harness, team_id: &str) -> String {
    harness.one(SELECT_ROSTER, &[&team_id]).await
}

fn parsed_roster(text: &str) -> Vec<Member> {
    serde_json::from_str(text).expect("the stored roster")
}

struct MemberAddEnvironment<'deps> {
    settings: Settings,
    availability: Availability,
    budget: FakeBudget,
    timeout: Duration,
    store: &'deps PostgresStore,
}

impl<'deps> MemberAddEnvironment<'deps> {
    fn new(store: &'deps PostgresStore) -> Self {
        Self {
            settings: Settings {
                max_internal_user_budget: None,
                internal_user_budget_duration: None,
            },
            availability: Availability::default(),
            budget: FakeBudget::resolving(None),
            timeout: MEMBER_ADD_TX_TIMEOUT,
            store,
        }
    }

    fn deps(&self) -> TeamMemberAddDeps<'_> {
        self.deps_with(&self.budget)
    }

    fn deps_with<'borrow>(
        &'borrow self,
        budget: &'borrow dyn MemberBudgetSelection,
    ) -> TeamMemberAddDeps<'borrow> {
        TeamMemberAddDeps {
            client: PrismaClient {
                writer: self.store,
                reader: self.store,
                availability: &self.availability,
            },
            settings: &self.settings,
            params: None,
            budget,
            timeout: self.timeout,
        }
    }
}

struct Harness {
    fixture: PostgresFixture,
    pool: Pool,
    store: PostgresStore,
}

impl Harness {
    async fn open(max_size: usize) -> Self {
        let url = PostgresEnvironment::parse_from(["team-member-add-tests"])
            .url
            .map(SecretString::from);
        let mut statements = pinned_schema::statements()
            .await
            .expect("the pinned schema statements");
        statements.push(FAILURES.to_owned());
        let mut task = PostgresFixture::provision_with_statements(url.as_ref(), statements);
        let fixture = task.resolve().await.expect("a provisioned database");
        let config: Config = fixture
            .options
            .url
            .expose_secret()
            .parse()
            .expect("the database url");
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(max_size)
            .build()
            .expect("the connection pool");
        let store = PostgresStore {
            pool: Some(pool.clone()),
        };
        Self {
            fixture,
            pool,
            store,
        }
    }

    async fn close(self) {
        self.pool.close();
        self.fixture
            .close_async()
            .await
            .expect("the fixture closes");
    }

    async fn exec(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) {
        let client = self.pool.get().await.expect("a pooled connection");
        client.execute(sql, params).await.expect("the statement");
    }

    async fn one<T>(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> T
    where
        T: for<'row> FromSql<'row>,
    {
        let client = self.pool.get().await.expect("a pooled connection");
        client.query_one(sql, params).await.expect("the row").get(0)
    }

    async fn count(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> i64 {
        self.one(sql, params).await
    }
}

#[tokio::test]
async fn add_replaces_the_stale_snapshot_and_returns_the_final_roster() {
    let harness = Harness::open(2).await;
    let stored = member(Some("test-stored"), Some("test-stored@example.com"));
    let seeded = serde_json::to_string(from_ref(&stored)).expect("the seeded roster");
    harness.exec(INSERT_TEAM, &[&"test-team", &seeded]).await;
    let environment = MemberAddEnvironment::new(&harness.store);
    let ghost = member(Some("test-ghost"), None);
    let mut team_row = team("test-team", &[stored.clone(), ghost]);
    let addition = member(Some("test-added"), Some("test-added@example.com"));
    let call = request("test-team", vec![addition.clone()]);
    let result =
        add_team_members_to_team(environment.deps(), &call, &mut team_row, &caller(), None)
            .await
            .expect("the member add");
    let expected = vec![stored, addition];
    assert_eq!(team_row.fields.base.members_with_roles, expected);
    assert_eq!(result.updated_users.len(), 1);
    assert_eq!(result.updated_users[0].user_id, "test-added");
    assert_eq!(result.updated_team_memberships.len(), 1);
    assert_eq!(result.updated_team_memberships[0].user_id, "test-added");
    let decoded = decode_team_record(Some(&result.team))
        .expect("the decoded row")
        .expect("the team");
    assert_eq!(decoded.fields.base.members_with_roles, expected);
    let stored_text = roster_text(&harness, "test-team").await;
    assert_eq!(parsed_roster(&stored_text), expected);
    let stamped: bool = harness.one(SELECT_STAMPED, &[&"test-team"]).await;
    assert!(stamped);
    assert_eq!(harness.count(COUNT_USERS, &[&"test-added"]).await, 1);
    assert_eq!(harness.count(COUNT_MEMBERSHIPS, &[&"test-added"]).await, 1);
    harness.close().await;
}

#[tokio::test]
async fn add_keeps_a_roster_change_written_while_it_waits() {
    let harness = Harness::open(2).await;
    let first = member(Some("test-first"), None);
    let seeded = serde_json::to_string(from_ref(&first)).expect("the seeded roster");
    harness.exec(INSERT_TEAM, &[&"test-team", &seeded]).await;
    let environment = MemberAddEnvironment::new(&harness.store);
    let mut concurrent = harness.pool.get().await.expect("a pooled connection");
    let waiting = concurrent
        .transaction()
        .await
        .expect("the second transaction");
    waiting
        .execute(LOCK_SQL, &[&"test-team"])
        .await
        .expect("the lock");
    let winner = member(Some("test-winner"), None);
    let rewritten =
        serde_json::to_string(&[first.clone(), winner.clone()]).expect("the changed roster");
    waiting
        .execute(REWRITE_ROSTER, &[&"test-team", &rewritten])
        .await
        .expect("the roster change");
    let mut team_row = team("test-team", from_ref(&first));
    let added = member(Some("test-added"), None);
    let call = request("test-team", vec![added.clone()]);
    let authenticate = caller();
    let release = async {
        sleep(Duration::from_millis(200)).await;
        waiting.commit().await.expect("the commit");
    };
    let add = add_team_members_to_team(
        environment.deps(),
        &call,
        &mut team_row,
        &authenticate,
        None,
    );
    let ((), result) = tokio::join!(release, add);
    result.expect("the member add");
    let expected = vec![first.clone(), winner, added];
    assert_eq!(team_row.fields.base.members_with_roles, expected);
    let stored_text = roster_text(&harness, "test-team").await;
    assert_eq!(parsed_roster(&stored_text), expected);
    harness.close().await;
}

#[tokio::test]
async fn deleted_team_before_the_lock_is_404_and_writes_nothing() {
    let harness = Harness::open(2).await;
    let seeded =
        serde_json::to_string(&[member(Some("test-first"), None)]).expect("the seeded roster");
    harness.exec(INSERT_TEAM, &[&"test-team", &seeded]).await;
    let environment = MemberAddEnvironment::new(&harness.store);
    let mut remover = harness.pool.get().await.expect("a pooled connection");
    let deletion = remover.transaction().await.expect("the delete transaction");
    deletion
        .execute(LOCK_SQL, &[&"test-team"])
        .await
        .expect("the lock");
    deletion
        .execute(DELETE_TEAM, &[&"test-team"])
        .await
        .expect("the delete");
    deletion.commit().await.expect("the commit");
    let mut team_row = team("test-team", &[]);
    let call = request("test-team", vec![member(Some("test-added"), None)]);
    let error = add_team_members_to_team(environment.deps(), &call, &mut team_row, &caller(), None)
        .await
        .expect_err("the deleted team");
    assert_eq!(
        error.to_string(),
        "Team=test-team was deleted while this member add was running"
    );
    assert_eq!(error.status(), 404);
    assert_eq!(harness.count(COUNT_USERS, &[&"test-added"]).await, 0);
    assert_eq!(harness.count(COUNT_MEMBERSHIPS, &[&"test-added"]).await, 0);
    harness.close().await;
}

#[tokio::test]
async fn deleted_team_while_waiting_is_404_and_writes_nothing() {
    let harness = Harness::open(2).await;
    let seeded =
        serde_json::to_string(&[member(Some("test-first"), None)]).expect("the seeded roster");
    harness.exec(INSERT_TEAM, &[&"test-team", &seeded]).await;
    let environment = MemberAddEnvironment::new(&harness.store);
    let mut remover = harness.pool.get().await.expect("a pooled connection");
    let deletion = remover.transaction().await.expect("the delete transaction");
    deletion
        .execute(LOCK_SQL, &[&"test-team"])
        .await
        .expect("the lock");
    deletion
        .execute(DELETE_TEAM, &[&"test-team"])
        .await
        .expect("the delete");
    let mut team_row = team("test-team", &[]);
    let call = request("test-team", vec![member(Some("test-added"), None)]);
    let authenticate = caller();
    let release = async {
        sleep(Duration::from_millis(200)).await;
        deletion.commit().await.expect("the commit");
    };
    let add = add_team_members_to_team(
        environment.deps(),
        &call,
        &mut team_row,
        &authenticate,
        None,
    );
    let ((), result) = tokio::join!(release, add);
    let error = result.expect_err("the deleted team");
    assert_eq!(
        error.to_string(),
        "Team=test-team was deleted while this member add was running"
    );
    assert_eq!(harness.count(COUNT_USERS, &[&"test-added"]).await, 0);
    assert_eq!(harness.count(COUNT_MEMBERSHIPS, &[&"test-added"]).await, 0);
    harness.close().await;
}

#[tokio::test]
async fn failed_roster_write_rolls_back_every_write() {
    let harness = Harness::open(2).await;
    let existing = member(Some("test-existing"), None);
    let seeded = serde_json::to_string(from_ref(&existing)).expect("the seeded roster");
    harness.exec(INSERT_TEAM, &[&"test-team", &seeded]).await;
    harness.exec(INSERT_FAILURE, &[&"roster"]).await;
    let environment = MemberAddEnvironment::new(&harness.store);
    let mut team_row = team("test-team", from_ref(&existing));
    let addition = member(Some("test-added"), Some("test-added@example.com"));
    let call = request("test-team", vec![addition.clone()]);
    let error = add_team_members_to_team(environment.deps(), &call, &mut team_row, &caller(), None)
        .await
        .expect_err("the injected roster failure");
    assert_eq!(error.status(), 500);
    assert_eq!(harness.count(COUNT_USERS, &[&"test-added"]).await, 0);
    assert_eq!(harness.count(COUNT_MEMBERSHIPS, &[&"test-added"]).await, 0);
    let stored_text = roster_text(&harness, "test-team").await;
    assert_eq!(parsed_roster(&stored_text), vec![existing.clone()]);
    // the merge runs on the locked roster before the write, so the caller's row holds it too
    assert_eq!(
        team_row.fields.base.members_with_roles,
        vec![existing, addition]
    );
    harness.close().await;
}

#[tokio::test]
async fn several_adds_finish_on_a_pool_of_two() {
    let harness = Harness::open(2).await;
    let base = member(Some("test-base"), None);
    let seeded = serde_json::to_string(from_ref(&base)).expect("the seeded roster");
    harness.exec(INSERT_TEAM, &[&"test-team", &seeded]).await;
    let environment = MemberAddEnvironment::new(&harness.store);
    let authenticate = caller();
    let mut team_one = team("test-team", from_ref(&base));
    let mut team_two = team("test-team", from_ref(&base));
    let mut team_three = team("test-team", from_ref(&base));
    let call_one = request("test-team", vec![member(Some("test-a"), None)]);
    let call_two = request("test-team", vec![member(Some("test-b"), None)]);
    let call_three = request("test-team", vec![member(Some("test-c"), None)]);
    let one = add_team_members_to_team(
        environment.deps(),
        &call_one,
        &mut team_one,
        &authenticate,
        None,
    );
    let two = add_team_members_to_team(
        environment.deps(),
        &call_two,
        &mut team_two,
        &authenticate,
        None,
    );
    let three = add_team_members_to_team(
        environment.deps(),
        &call_three,
        &mut team_three,
        &authenticate,
        None,
    );
    let (first, second, third) = tokio::join!(one, two, three);
    first.expect("the first add");
    second.expect("the second add");
    third.expect("the third add");
    let stored_text = roster_text(&harness, "test-team").await;
    let ids: BTreeSet<String> = parsed_roster(&stored_text)
        .into_iter()
        .filter_map(|entry| entry.base.user_id)
        .collect();
    let expected: BTreeSet<String> = ["test-a", "test-b", "test-base", "test-c"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    assert_eq!(ids, expected);
    harness.close().await;
}

#[tokio::test]
async fn add_creates_a_member_named_only_by_email() {
    let harness = Harness::open(2).await;
    let seeded = "[]".to_owned();
    harness.exec(INSERT_TEAM, &[&"test-team", &seeded]).await;
    let environment = MemberAddEnvironment::new(&harness.store);
    let mut team_row = team("test-team", &[]);
    let call = request(
        "test-team",
        vec![member(None, Some("test-new@example.com"))],
    );
    let result =
        add_team_members_to_team(environment.deps(), &call, &mut team_row, &caller(), None)
            .await
            .expect("the member add");
    let created = &result.updated_users[0];
    assert_eq!(created.user_email.as_deref(), Some("test-new@example.com"));
    assert!(
        !created.user_id.is_empty(),
        "the created user keeps its generated id"
    );
    let roster = &team_row.fields.base.members_with_roles;
    assert_eq!(roster.len(), 1);
    assert_eq!(
        roster[0].base.user_id.as_deref(),
        Some(created.user_id.as_str())
    );
    assert_eq!(
        roster[0].base.user_email.as_deref(),
        Some("test-new@example.com")
    );
    assert_eq!(harness.count(COUNT_USERS, &[&created.user_id]).await, 1);
    assert_eq!(
        harness.count(COUNT_MEMBERSHIPS, &[&created.user_id]).await,
        1
    );
    harness.close().await;
}

#[tokio::test]
async fn add_reuses_the_user_registered_with_the_email() {
    let harness = Harness::open(2).await;
    let seeded = "[]".to_owned();
    harness.exec(INSERT_TEAM, &[&"test-team", &seeded]).await;
    harness
        .exec(INSERT_USER, &[&"test-known", &"test-known@example.com"])
        .await;
    let environment = MemberAddEnvironment::new(&harness.store);
    let mut team_row = team("test-team", &[]);
    let call = request(
        "test-team",
        vec![member(None, Some("test-known@example.com"))],
    );
    let result =
        add_team_members_to_team(environment.deps(), &call, &mut team_row, &caller(), None)
            .await
            .expect("the member add");
    assert_eq!(result.updated_users[0].user_id, "test-known");
    let linked: bool = harness
        .one(SELECT_TEAM_LINKED, &[&"test-team", &"test-known"])
        .await;
    assert!(linked, "the existing user joins the team's list");
    let roster = &team_row.fields.base.members_with_roles;
    assert_eq!(roster[0].base.user_id.as_deref(), Some("test-known"));
    assert_eq!(harness.count(COUNT_USERS, &[&"test-known"]).await, 1);
    assert_eq!(harness.count(COUNT_MEMBERSHIPS, &[&"test-known"]).await, 1);
    harness.close().await;
}

// the member budget records the actor it resolved and needs the add's own connection
#[derive(Default)]
struct ObservedBudget {
    actors: Mutex<Vec<String>>,
}

#[async_trait]
impl MemberBudgetSelection for ObservedBudget {
    async fn resolve<'call>(
        &self,
        request: &'call MemberBudgetRequest<'call>,
        session: Option<&'call DbSession<'call>>,
    ) -> Result<Option<String>, MemberRowWriteError> {
        self.actors
            .lock()
            .expect("the actor list")
            .push(request.actor.to_owned());
        if session.is_none() {
            return Err(MemberRowWriteError::Budget(Box::new(Error::other(
                "the budget needs the transaction",
            ))));
        }
        Ok(None)
    }
}

#[tokio::test]
async fn the_proxy_admin_name_falls_back_to_litellm_default() {
    let harness = Harness::open(2).await;
    let seeded = "[]".to_owned();
    harness.exec(INSERT_TEAM, &[&"test-team", &seeded]).await;
    let environment = MemberAddEnvironment::new(&harness.store);
    let budget = ObservedBudget::default();
    let anonymous =
        UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).expect("the caller");
    let mut first = team("test-team", &[]);
    let first_call = request("test-team", vec![member(Some("test-one"), None)]);
    add_team_members_to_team(
        environment.deps_with(&budget),
        &first_call,
        &mut first,
        &anonymous,
        Some("test-override"),
    )
    .await
    .expect("the first member add");
    let mut second = team("test-team", &[]);
    let second_call = request("test-team", vec![member(Some("test-two"), None)]);
    add_team_members_to_team(
        environment.deps_with(&budget),
        &second_call,
        &mut second,
        &anonymous,
        None,
    )
    .await
    .expect("the second member add");
    let actors = budget.actors.lock().expect("the actor list").clone();
    assert_eq!(
        actors,
        vec![
            "test-override".to_owned(),
            LITELLM_PROXY_ADMIN_NAME.to_owned()
        ]
    );
    harness.close().await;
}

#[tokio::test]
async fn a_create_key_that_names_no_user_column_is_rejected() {
    let harness = Harness::open(2).await;
    let mut client = harness.pool.get().await.expect("a pooled connection");
    let transaction = client.transaction().await.expect("the transaction");
    let tables = SessionMemberTables {
        session: &transaction,
    };
    let mut create = BTreeMap::new();
    create.insert(
        "test_column".to_owned(),
        JsonData::String("test-value".to_owned()),
    );
    let error = tables
        .upsert_user(&create)
        .await
        .expect_err("the unknown user column");
    assert!(
        matches!(&error, MemberRowWriteError::Column { field } if field.as_str() == "test_column"),
        "the guard names the key it refused: {error}"
    );
    transaction.commit().await.expect("the commit");
    harness.close().await;
}

#[tokio::test]
async fn vanished_team_at_the_roster_write_is_404_and_rolls_back() {
    let harness = Harness::open(2).await;
    let existing = member(Some("test-existing"), None);
    let seeded = serde_json::to_string(from_ref(&existing)).expect("the seeded roster");
    harness.exec(INSERT_TEAM, &[&"test-team", &seeded]).await;
    harness.exec(INSERT_FAILURE, &[&"vanish"]).await;
    let environment = MemberAddEnvironment::new(&harness.store);
    let mut team_row = team("test-team", from_ref(&existing));
    let call = request("test-team", vec![member(Some("test-added"), None)]);
    let error = add_team_members_to_team(environment.deps(), &call, &mut team_row, &caller(), None)
        .await
        .expect_err("the roster write found no team");
    assert_eq!(
        error.to_string(),
        "Team=test-team was deleted while this member add was running"
    );
    assert_eq!(error.status(), 404);
    assert_eq!(harness.count(COUNT_USERS, &[&"test-added"]).await, 0);
    assert_eq!(harness.count(COUNT_MEMBERSHIPS, &[&"test-added"]).await, 0);
    let stored_text = roster_text(&harness, "test-team").await;
    assert_eq!(parsed_roster(&stored_text), vec![existing]);
    harness.close().await;
}

#[tokio::test]
async fn member_errors_keep_b1206_status_and_detail() {
    let harness = Harness::open(2).await;
    let seeded = "[]".to_owned();
    harness.exec(INSERT_TEAM, &[&"test-team", &seeded]).await;
    harness
        .exec(
            INSERT_USER,
            &[&"test-duplicate-one", &"test-shared@example.com"],
        )
        .await;
    harness
        .exec(
            INSERT_USER,
            &[&"test-duplicate-two", &"test-shared@example.com"],
        )
        .await;
    let environment = MemberAddEnvironment::new(&harness.store);
    let mut team_row = team("test-team", &[]);
    let call = request(
        "test-team",
        vec![member(None, Some("test-shared@example.com"))],
    );
    let error = add_team_members_to_team(environment.deps(), &call, &mut team_row, &caller(), None)
        .await
        .expect_err("the duplicate email");
    assert!(matches!(&error, MemberAddError::Member(_)));
    assert_eq!(error.status(), 500);
    assert_eq!(
        error.to_string(),
        "Unable to add user - test-shared@example.com, to team - test-team, for reason - Multiple users with this email found in db. Please use 'user_id' instead."
    );
    harness.close().await;
}

#[tokio::test]
async fn add_resolves_the_member_budget_on_the_locked_transaction() {
    let harness = Harness::open(2).await;
    let seeded = "[]".to_owned();
    harness.exec(INSERT_TEAM, &[&"test-team", &seeded]).await;
    let environment = MemberAddEnvironment::new(&harness.store);
    let budget = ObservedBudget::default();
    let mut team_row = team("test-team", &[]);
    let call = request("test-team", vec![member(Some("test-added"), None)]);
    let result = add_team_members_to_team(
        environment.deps_with(&budget),
        &call,
        &mut team_row,
        &caller(),
        None,
    )
    .await
    .expect("the member add");
    assert_eq!(result.updated_users[0].user_id, "test-added");
    let actors = budget.actors.lock().expect("the actor list").clone();
    assert_eq!(actors, vec!["test-admin".to_owned()]);
    harness.close().await;
}

#[tokio::test]
async fn a_lock_wait_past_the_deadline_is_500_and_writes_nothing() {
    let harness = Harness::open(2).await;
    let existing = member(Some("test-existing"), None);
    let seeded = serde_json::to_string(from_ref(&existing)).expect("the seeded roster");
    harness.exec(INSERT_TEAM, &[&"test-team", &seeded]).await;
    let mut environment = MemberAddEnvironment::new(&harness.store);
    environment.timeout = Duration::from_millis(100);
    let mut holder = harness.pool.get().await.expect("a pooled connection");
    let locking = holder.transaction().await.expect("the lock transaction");
    locking
        .execute(LOCK_SQL, &[&"test-team"])
        .await
        .expect("the lock");
    let mut team_row = team("test-team", from_ref(&existing));
    let call = request("test-team", vec![member(Some("test-added"), None)]);
    let error = add_team_members_to_team(environment.deps(), &call, &mut team_row, &caller(), None)
        .await
        .expect_err("the add outlives its deadline");
    assert!(matches!(&error, MemberAddError::Timeout { seconds: 0 }));
    assert_eq!(error.status(), 500);
    assert_eq!(MEMBER_ADD_TX_TIMEOUT, Duration::from_secs(5));
    locking.rollback().await.expect("the rollback");
    drop(holder);
    assert_eq!(harness.count(COUNT_USERS, &[&"test-added"]).await, 0);
    assert_eq!(harness.count(COUNT_MEMBERSHIPS, &[&"test-added"]).await, 0);
    let stored_text = roster_text(&harness, "test-team").await;
    assert_eq!(parsed_roster(&stored_text), vec![existing]);
    harness.close().await;
}
