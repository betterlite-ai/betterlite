#![cfg(test)]

use std::slice::from_ref;

use betterlite_db::team_repository::decoder::decode_team_record;
use betterlite_db::team_rows::member::{Member, MemberBase, MemberRole};
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Serialize;
use tokio_postgres::types::{FromSql, ToSql};
use tokio_postgres::{Config, NoTls};

use crate::member_request_contracts::members::{OneOrMany, TeamMemberAddRequest};
use crate::member_row_write::fixtures::rows::stored_user;

use super::{update_team_members_list, write_members_with_roles};

const INSERT_TEAM: &str = r#"INSERT INTO "LiteLLM_TeamTable" ("team_id", "members_with_roles", "admins", "members", "models", "updated_at") VALUES ($1, $2::text::jsonb, ARRAY[]::TEXT[], ARRAY[]::TEXT[], ARRAY[]::TEXT[], TIMESTAMP '2000-01-01 00:00:00')"#;
const SELECT_STORED_ROSTER: &str =
    r#"SELECT "members_with_roles"::text FROM "LiteLLM_TeamTable" WHERE "team_id" = $1"#;
const SELECT_STAMPED: &str = r#"SELECT ("updated_at" > TIMESTAMP '2001-01-01 00:00:00') FROM "LiteLLM_TeamTable" WHERE "team_id" = $1"#;

#[derive(Parser)]
struct Environment {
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

fn request(members: Vec<Member>) -> TeamMemberAddRequest {
    TeamMemberAddRequest {
        member: OneOrMany::Many(members),
        team_id: "team-1".to_owned(),
        max_budget_in_team: None,
        budget_duration: None,
        allowed_models: None,
    }
}

// the team row's typed source: untyped JSON is not allowed outside a passthrough
#[derive(Serialize)]
struct TeamJson<'team> {
    team_id: &'team str,
    team_alias: &'team str,
    models: &'team [&'team str],
    members_with_roles: &'team [Member],
}

fn team(roster: &[Member]) -> LiteLLMTeamTable {
    let source = TeamJson {
        team_id: "team-1",
        team_alias: "case-team",
        models: &["gpt-4o"],
        members_with_roles: roster,
    };
    let value = serde_json::to_value(source).expect("the team json");
    serde_json::from_value(value).expect("a decodable team row")
}

fn roster_of(team_row: &LiteLLMTeamTable) -> &[Member] {
    &team_row.fields.base.members_with_roles
}

struct Harness {
    fixture: PostgresFixture,
    pool: Pool,
}

impl Harness {
    async fn open() -> Self {
        let url = Environment::parse_from(["team-member-add-roster-tests"])
            .url
            .map(SecretString::from);
        let statements = pinned_schema::statements()
            .await
            .expect("the pinned schema statements");
        let mut task = PostgresFixture::provision_with_statements(url.as_ref(), statements);
        let fixture = task.resolve().await.expect("a provisioned database");
        let config: Config = fixture
            .options
            .url
            .expose_secret()
            .parse()
            .expect("the database url");
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(2)
            .build()
            .expect("the connection pool");
        Self { fixture, pool }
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
}

#[test]
fn merge_appends_absent_members_in_request_order() {
    let existing = member(Some("existing"), Some("existing@example.com"));
    let mut team_row = team(from_ref(&existing));
    let users = [stored_user(
        "known-user",
        Some("known@example.com"),
        Vec::new(),
    )];
    let known = member(None, Some("known@example.com"));
    let duplicate = member(Some("existing"), None);
    let fresh = member(Some("fresh"), None);
    let call = request(vec![known, duplicate, fresh.clone()]);
    update_team_members_list(&call, &mut team_row, &users);
    assert_eq!(
        roster_of(&team_row),
        &[
            existing,
            member(Some("known-user"), Some("known@example.com")),
            fresh,
        ]
    );
}

#[test]
fn merge_dedupes_one_user_named_twice() {
    let users = [stored_user("dup", Some("dup@example.com"), Vec::new())];
    let by_email_first = request(vec![
        member(None, Some("dup@example.com")),
        member(Some("dup"), None),
    ]);
    let mut team_row = team(&[]);
    update_team_members_list(&by_email_first, &mut team_row, &users);
    assert_eq!(
        roster_of(&team_row),
        &[member(Some("dup"), Some("dup@example.com"))]
    );
    let by_id_first = request(vec![
        member(Some("dup"), None),
        member(None, Some("dup@example.com")),
    ]);
    let mut second_row = team(&[]);
    update_team_members_list(&by_id_first, &mut second_row, &users);
    assert_eq!(
        roster_of(&second_row),
        &[member(Some("dup"), Some("dup@example.com"))]
    );
}

#[test]
fn merge_skips_roster_members_by_id_or_email() {
    let roster = vec![
        member(Some("u1"), Some("a@example.com")),
        member(None, Some("b@example.com")),
    ];
    let mut team_row = team(&roster);
    let call = request(vec![
        member(Some("u1"), Some("other@example.com")),
        member(Some("u2"), Some("b@example.com")),
        member(Some("U1"), None),
    ]);
    update_team_members_list(&call, &mut team_row, &[]);
    assert_eq!(
        roster_of(&team_row),
        &[
            member(Some("u1"), Some("a@example.com")),
            member(None, Some("b@example.com")),
            member(Some("U1"), None),
        ]
    );
}

#[test]
fn merge_keeps_the_resolved_identity() {
    let users = [stored_user("u1", Some("stored@example.com"), Vec::new())];
    let mut team_row = team(&[]);
    let mut supplied = member(Some("u1"), Some("caller@example.com"));
    supplied.role = MemberRole::Admin;
    let call = request(vec![
        supplied,
        member(None, Some("stored@example.com")),
        member(Some("missing"), None),
    ]);
    update_team_members_list(&call, &mut team_row, &users);
    let mut expected_admin = member(Some("u1"), Some("caller@example.com"));
    expected_admin.role = MemberRole::Admin;
    assert_eq!(
        roster_of(&team_row),
        &[expected_admin, member(Some("missing"), None)]
    );
}

#[test]
fn merge_changes_only_members_with_roles() {
    let mut team_row = team(&[]);
    let call = request(vec![member(Some("u9"), None)]);
    update_team_members_list(&call, &mut team_row, &[]);
    assert_eq!(
        team_row.fields.base.team_alias.as_deref(),
        Some("case-team")
    );
    assert_eq!(team_row.fields.base.models, vec!["gpt-4o".to_owned()]);
    assert_eq!(roster_of(&team_row), &[member(Some("u9"), None)]);
}

#[tokio::test]
async fn write_stores_roster_in_order_and_stamps_updated_at() {
    let harness = Harness::open().await;
    let first = member(Some("test-u1"), Some("test-a@example.com"));
    let second = member(Some("test-u2"), None);
    let seeded = serde_json::to_string(from_ref(&first)).expect("the seeded roster");
    harness.exec(INSERT_TEAM, &[&"team-1", &seeded]).await;
    let mut client = harness.pool.get().await.expect("a pooled connection");
    let transaction = client.transaction().await.expect("the transaction");
    let record = write_members_with_roles(&transaction, "team-1", &[first.clone(), second.clone()])
        .await
        .expect("the roster write")
        .expect("the updated row");
    transaction.commit().await.expect("the commit");
    let decoded = decode_team_record(Some(&record))
        .expect("the decoded row")
        .expect("the team");
    assert_eq!(
        decoded.fields.base.members_with_roles,
        vec![first.clone(), second.clone()]
    );
    let stored: String = harness.one(SELECT_STORED_ROSTER, &[&"team-1"]).await;
    let parsed: Vec<Member> = serde_json::from_str(&stored).expect("the stored roster");
    assert_eq!(parsed, vec![first, second]);
    let stamped: bool = harness.one(SELECT_STAMPED, &[&"team-1"]).await;
    assert!(stamped);
    harness.close().await;
}

#[tokio::test]
async fn write_returns_none_for_a_missing_team() {
    let harness = Harness::open().await;
    let mut client = harness.pool.get().await.expect("a pooled connection");
    let transaction = client.transaction().await.expect("the transaction");
    let written = write_members_with_roles(
        &transaction,
        "absent-team",
        &[member(Some("test-u1"), None)],
    )
    .await
    .expect("the roster write");
    assert!(written.is_none());
    transaction.commit().await.expect("the commit");
    harness.close().await;
}
