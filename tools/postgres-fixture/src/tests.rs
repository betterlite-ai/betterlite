#![cfg(test)]

use std::collections::BTreeMap;
use std::future::{Future as _, poll_fn};
use std::task::Poll;
use std::{process, time::Duration};

use chrono::DateTime;
use clap::Parser;
use rstest::rstest;
use rust_decimal::Decimal;
use tokio::runtime::{Builder, Runtime};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};
use tokio_postgres::{Client, NoTls, types::FromSqlOwned};

use crate::connection::{
    DatabaseNameGenerator, PostgresFixture, RandomDatabaseName, configured_options,
};
use crate::dashboard::payload::JsonPayload;
use crate::error::FixtureError;
use crate::finops::FinOpsSeed;
use crate::finops::model::OrganizationRow;
use crate::fixtures::http_scenarios::{ScenarioSetup, apply_setup};
use crate::seed::{
    AccessGroupRow, BudgetRow, CallerRole, DatabaseFixture, FixtureSeed, JwtMappingRow, KeyRow,
    Membership, OrganizationMembershipRow, ProjectRow, TeamRow, UserRow,
};
use secrecy::{ExposeSecret as _, SecretString};

fn url(value: &str) -> SecretString {
    SecretString::from(value.to_owned())
}
#[derive(Parser)]
struct TestEnvironment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    postgres_test_url: Option<String>,
}
pub(crate) fn postgres_url() -> SecretString {
    let configured = TestEnvironment::parse_from(["postgres-fixture-tests"]).postgres_test_url;
    url(&configured.expect("POSTGRES_TEST_URL is set, by CI or by nextest's postgres setup script"))
}
pub(crate) async fn connect_client(connection_url: &SecretString) -> (Client, JoinSet<()>) {
    let (client, connection) = tokio_postgres::connect(connection_url.expose_secret(), NoTls)
        .await
        .unwrap();
    let mut driver = JoinSet::new();
    driver.spawn(async move {
        connection.await.unwrap();
    });
    (client, driver)
}
async fn close_driver(client: Client, mut driver: JoinSet<()>) {
    drop(client);
    driver.join_next().await.unwrap().unwrap();
}
async fn database_exists(admin: &Client, database: &str) -> bool {
    admin
        .query_opt("SELECT 1 FROM pg_database WHERE datname = $1", &[&database])
        .await
        .unwrap()
        .is_some()
}
fn fixture_seed(user_id: &str, token: &str) -> FixtureSeed {
    let mut seed = FixtureSeed::default();
    seed.users.push(UserRow {
        user_id: user_id.to_owned(),
        user_email: None,
        models: Vec::new(),
    });
    seed.keys.push(KeyRow::new(token, user_id));
    seed
}
#[test]
fn configured_url_wins() {
    configured_options(Some(&url("postgresql://u:p@localhost/db"))).unwrap();
}
#[test]
fn missing_url_fails() {
    assert!(matches!(
        configured_options(None),
        Err(FixtureError::MissingConfiguredUrl)
    ));
}
#[test]
fn empty_configured_url_fails() {
    assert!(matches!(
        configured_options(Some(&url(""))),
        Err(FixtureError::EmptyConfiguredUrl)
    ));
    assert!(matches!(
        configured_options(Some(&url("not-postgres"))),
        Err(FixtureError::InvalidConfiguredUrl { .. })
    ));
}
#[tokio::test]
async fn createdb_privilege_failure() {
    let admin_url = postgres_url();
    let (admin, _driver) = connect_client(&admin_url).await;
    // CI shares one server across runs and its admin user isn't fixture, so the role is unique, dropped after, and built into the URL
    let role = format!("fixture_nocreatedb_{}", process::id());
    admin
        .batch_execute(&format!(
            "CREATE ROLE {role} LOGIN PASSWORD 'fixture+secret'"
        ))
        .await
        .unwrap();
    let (scheme, address) = admin_url.expose_secret().split_once("://").unwrap();
    let host = address.rsplit_once('@').unwrap().1;
    let restricted_url = url(&format!("{scheme}://{role}:fixture+secret@{host}"));
    let mut generator = RandomDatabaseName;
    let result = PostgresFixture::provision_with_name_generator(
        Some(&restricted_url),
        &FixtureSeed::default(),
        &mut generator,
    )
    .resolve()
    .await;
    admin
        .batch_execute(&format!("DROP ROLE {role}"))
        .await
        .unwrap();
    assert!(matches!(
        result,
        Err(FixtureError::Database(_) | FixtureError::SetupCleanup { .. })
    ));
}
#[tokio::test]
async fn statement_fixtures_are_separate_copies_of_one_schema() {
    let admin_url = postgres_url();
    let statements = vec!["CREATE TABLE rows (value TEXT)".to_owned()];
    let first = PostgresFixture::provision_with_statements(Some(&admin_url), statements.clone())
        .resolve()
        .await
        .unwrap();
    let second = PostgresFixture::provision_with_statements(Some(&admin_url), statements)
        .resolve()
        .await
        .unwrap();
    let (writer, first_driver) = connect_client(&first.options.url).await;
    writer
        .batch_execute("INSERT INTO rows VALUES ('first')")
        .await
        .unwrap();
    assert_eq!(
        fixture_scalar::<String>(&first, "SELECT value FROM rows").await,
        "first"
    );
    assert_eq!(
        fixture_scalar::<i64>(&second, "SELECT count(*) FROM rows").await,
        0
    );
    let first_database = fixture_scalar::<String>(&first, "SELECT current_database()").await;
    let second_database = fixture_scalar::<String>(&second, "SELECT current_database()").await;
    close_driver(writer, first_driver).await;
    first.close_async().await.unwrap();
    second.close_async().await.unwrap();
    let (admin, _driver) = connect_client(&admin_url).await;
    let statement = "SELECT 1 FROM pg_database WHERE datname = ANY($1)";
    let names = vec![first_database, second_database];
    let databases = admin.query(statement, &[&names]).await.unwrap();
    assert!(databases.is_empty());
}
#[rstest]
#[case::underscore("verify_full")]
#[case::allow("allow")]
fn rejects_unknown_tls_mode(#[case] value: &str) {
    let configured = url(&format!("postgresql://u:p@localhost/db?sslmode={value}"));
    assert!(
        matches!(configured_options(Some(&configured)), Err(FixtureError::UnknownTlsMode { value: actual }) if actual == value)
    );
}
#[rstest]
#[case::conflicting(CallerRole::ProxyAdmin)]
#[case::matching(CallerRole::InternalUser)]
fn validates_user_roles(#[case] second_role: CallerRole) {
    let mut seed = fixture_seed("user", "first-token");
    seed.keys.first_mut().unwrap().role = Some(CallerRole::InternalUser);
    seed.keys.push(KeyRow {
        token: url("second-token"),
        user_id: "user".to_owned(),
        team_id: None,
        role: Some(second_role),
        blocked: None,
        expires: None,
        models: Vec::new(),
        allowed_routes: Vec::new(),
        access_group_ids: Vec::new(),
        project_id: None,
        metadata: BTreeMap::new(),
    });
    let result = seed.validate();
    if second_role == CallerRole::InternalUser {
        result.unwrap();
    } else {
        assert!(
            matches!(result, Err(FixtureError::ConflictingUserRole { user_id }) if user_id == "user")
        );
    }
}
impl KeyRow {
    // The bare row repeats across the fixture's own seeds: a key with no team, role or state.
    pub(crate) fn new(token: &str, user_id: &str) -> Self {
        Self {
            token: url(token),
            user_id: user_id.to_owned(),
            team_id: None,
            role: None,
            blocked: None,
            expires: None,
            models: Vec::new(),
            allowed_routes: Vec::new(),
            access_group_ids: Vec::new(),
            project_id: None,
            metadata: BTreeMap::new(),
        }
    }
}

#[test]
fn key_rows_compare_by_every_field() {
    let base = KeyRow::new("first-token", "user");
    assert_eq!(base, base.clone());
    let mut token = base.clone();
    token.token = url("second-token");
    assert_ne!(base, token);
    let mut user = base.clone();
    user.user_id = "other-user".to_owned();
    assert_ne!(base, user);
    let mut team = base.clone();
    team.team_id = Some("other-team".to_owned());
    assert_ne!(base, team);
    let mut role = base.clone();
    role.role = Some(CallerRole::ProxyAdmin);
    assert_ne!(base, role);
    let mut blocked = base.clone();
    blocked.blocked = Some(false);
    assert_ne!(base, blocked);
    let mut expires = base.clone();
    expires.expires = DateTime::from_timestamp(1_577_836_801, 0);
    assert_ne!(base, expires);
    let mut models = base.clone();
    models.models = vec!["gpt-second".to_owned()];
    assert_ne!(base, models);
    let mut routes = base.clone();
    routes.allowed_routes = vec!["/v1/chat/completions".to_owned()];
    assert_ne!(base, routes);
    let mut groups = base.clone();
    groups.access_group_ids = vec!["group-second".to_owned()];
    assert_ne!(base, groups);
    let mut project = base.clone();
    project.project_id = Some("project-second".to_owned());
    assert_ne!(base, project);
    let mut metadata = base.clone();
    metadata.metadata = BTreeMap::from([(
        "allowed_tools".to_owned(),
        JsonPayload::Text("get_weather".to_owned()),
    )]);
    assert_ne!(base, metadata);
}

#[tokio::test]
async fn key_rows_write_blocked_and_expires() {
    let mut seed = fixture_seed("key-state-user", "open-token");
    seed.keys.push(KeyRow {
        token: url("blocked-token"),
        user_id: "key-state-user".to_owned(),
        team_id: None,
        role: None,
        blocked: Some(true),
        expires: DateTime::from_timestamp(1_577_836_800, 0),
        models: Vec::new(),
        allowed_routes: Vec::new(),
        access_group_ids: Vec::new(),
        project_id: None,
        metadata: BTreeMap::new(),
    });
    let admin_url = postgres_url();
    let fixture = configured_fixture(&admin_url, &seed).await;
    let blocked = "SELECT count(*) FROM \"LiteLLM_VerificationToken\" WHERE \"blocked\" IS TRUE";
    assert_eq!(fixture_scalar::<i64>(&fixture, blocked).await, 1);
    let open = "SELECT count(*) FROM \"LiteLLM_VerificationToken\" WHERE \"blocked\" IS NULL";
    assert_eq!(fixture_scalar::<i64>(&fixture, open).await, 1);
    let expires = "SELECT extract(epoch from \"expires\")::bigint FROM \"LiteLLM_VerificationToken\" WHERE \"blocked\" IS TRUE";
    assert_eq!(
        fixture_scalar::<i64>(&fixture, expires).await,
        1_577_836_800
    );
    let unset = "SELECT count(*) FROM \"LiteLLM_VerificationToken\" WHERE \"expires\" IS NULL";
    assert_eq!(fixture_scalar::<i64>(&fixture, unset).await, 1);
    fixture.close_async().await.unwrap();
}

fn metadata_payload() -> BTreeMap<String, JsonPayload> {
    BTreeMap::from([
        (
            "allowed_tools".to_owned(),
            JsonPayload::Array(vec![JsonPayload::Text("get_weather".to_owned())]),
        ),
        (
            "guardrails".to_owned(),
            JsonPayload::Object(BTreeMap::from([(
                "modify_guardrails".to_owned(),
                JsonPayload::Bool(false),
            )])),
        ),
    ])
}

fn metadata_seed() -> FixtureSeed {
    let mut seed = fixture_seed("metadata-user", "metadata-token");
    let teams = [
        ("team-with", metadata_payload()),
        ("team-plain", BTreeMap::new()),
    ];
    for (team_id, metadata) in teams {
        seed.teams.push(TeamRow {
            team_id: team_id.to_owned(),
            team_alias: None,
            models: Vec::new(),
            access_group_ids: Vec::new(),
            metadata,
        });
    }
    seed.keys[0].metadata = metadata_payload();
    seed.keys.push(KeyRow::new("plain-token", "metadata-user"));
    seed
}

#[test]
fn seeds_without_metadata_parse_to_the_empty_default() {
    let fixture: DatabaseFixture = serde_json::from_str(
        r#"{
            "seed": {
                "users": [{"user_id": "metadata-user"}],
                "keys": [{"token": "plain-token", "user_id": "metadata-user"}],
                "teams": [{"team_id": "plain-team"}]
            }
        }"#,
    )
    .unwrap();
    assert!(fixture.seed.keys[0].metadata.is_empty());
    assert!(fixture.seed.teams[0].metadata.is_empty());
}

#[test]
fn unknown_team_fields_fail_to_parse() {
    let parsed: Result<DatabaseFixture, _> = serde_json::from_str(
        r#"{"seed": {"teams": [{"team_id": "team", "null_lists": ["owners"]}]}}"#,
    );
    let error = parsed.unwrap_err();
    assert!(error.is_data());
}

#[tokio::test]
async fn team_list_columns_stay_null_unless_the_seed_carries_values() {
    let parsed: DatabaseFixture = serde_json::from_str(
        r#"{
            "seed": {
                "teams": [
                    {"team_id": "model-team", "models": ["model-x"], "metadata": {"origin": "plain", "$betterlite_null_lists": ["models"]}},
                    {"team_id": "no-model-team"}
                ]
            }
        }"#,
    )
    .unwrap();
    let admin_url = postgres_url();
    let fixture = configured_fixture(&admin_url, &parsed.seed).await;
    let absent = "SELECT string_agg(concat_ws('|', \"team_id\", (\"models\" IS NULL)::text, (\"admins\" IS NULL)::text, (\"members\" IS NULL)::text), ',' ORDER BY \"team_id\") FROM \"LiteLLM_TeamTable\"";
    assert_eq!(
        fixture_scalar::<String>(&fixture, absent).await,
        "model-team|false|true|true,no-model-team|true|true|true"
    );
    let metadata = "SELECT concat_ws('|', \"metadata\"->>'origin', \"metadata\"->'$betterlite_null_lists') FROM \"LiteLLM_TeamTable\" WHERE \"team_id\" = 'model-team'";
    assert_eq!(
        fixture_scalar::<String>(&fixture, metadata).await,
        "plain|[\"models\"]"
    );
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn key_and_team_rows_write_their_metadata() {
    let seed = metadata_seed();
    let admin_url = postgres_url();
    let fixture = configured_fixture(&admin_url, &seed).await;
    let team_tool = "SELECT \"metadata\"->'allowed_tools'->>0 FROM \"LiteLLM_TeamTable\" WHERE \"team_id\" = 'team-with'";
    assert_eq!(
        fixture_scalar::<String>(&fixture, team_tool).await,
        "get_weather"
    );
    let team_guardrail = "SELECT \"metadata\"#>>'{guardrails,modify_guardrails}' FROM \"LiteLLM_TeamTable\" WHERE \"team_id\" = 'team-with'";
    assert_eq!(
        fixture_scalar::<String>(&fixture, team_guardrail).await,
        "false"
    );
    let key_tool = format!(
        "SELECT \"metadata\"->'allowed_tools'->>0 FROM \"LiteLLM_VerificationToken\" WHERE \"token\" = '{}'",
        FixtureSeed::key_hash("metadata-token")
    );
    assert_eq!(
        fixture_scalar::<String>(&fixture, &key_tool).await,
        "get_weather"
    );
    let plain_team =
        "SELECT \"metadata\"::text FROM \"LiteLLM_TeamTable\" WHERE \"team_id\" = 'team-plain'";
    assert_eq!(fixture_scalar::<String>(&fixture, plain_team).await, "{}");
    let plain_key = format!(
        "SELECT \"metadata\"::text FROM \"LiteLLM_VerificationToken\" WHERE \"token\" = '{}'",
        FixtureSeed::key_hash("plain-token")
    );
    assert_eq!(fixture_scalar::<String>(&fixture, &plain_key).await, "{}");
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn independent_databases_have_all_baseline_foreign_keys() {
    let seed = membership_seed();
    let admin_url = postgres_url();
    let first = configured_fixture(&admin_url, &seed).await;
    let second = configured_fixture(&admin_url, &seed).await;
    let statement = "SELECT count(*) FROM pg_constraint WHERE contype = 'f'";
    assert_eq!(fixture_scalar::<i64>(&first, statement).await, 14);
    assert_eq!(fixture_scalar::<i64>(&second, statement).await, 14);
    first.close_async().await.unwrap();
    second.close_async().await.unwrap();
}
#[tokio::test]
async fn existing_database_never_dropped() {
    let admin_url = postgres_url();
    let (admin, _driver) = connect_client(&admin_url).await;
    // CI shares one server across runs and names its admin database differently, so the database is unique and dropped after
    let name = format!("existing_{}", process::id());
    let base = admin_url.expose_secret().rsplit_once('/').unwrap().0;
    let configured = url(&format!("{base}/{name}"));
    admin
        .batch_execute(&format!("CREATE DATABASE {name}"))
        .await
        .unwrap();
    let fixture = configured_fixture(&configured, &FixtureSeed::default()).await;
    fixture.close_async().await.unwrap();
    assert!(database_exists(&admin, &name).await);
    let result = PostgresFixture::provision_with_name_generator(
        Some(&admin_url),
        &FixtureSeed::default(),
        &mut FixedName(name.clone()),
    )
    .resolve()
    .await;
    assert!(matches!(result, Err(FixtureError::Database(_))));
    assert!(database_exists(&admin, &name).await);
    admin
        .batch_execute(&format!("DROP DATABASE {name}"))
        .await
        .unwrap();
}
#[tokio::test]
async fn cleanup_after_failure() {
    let mut seed = fixture_seed("contains\0nul", "token");
    seed.keys.clear();
    let admin_url = postgres_url();
    let mut generator = FixedName("failed_fixture".to_owned());
    let result =
        PostgresFixture::provision_with_name_generator(Some(&admin_url), &seed, &mut generator)
            .resolve()
            .await;
    assert!(matches!(result, Err(FixtureError::Database(_))));
    let (admin, _driver) = connect_client(&admin_url).await;
    assert!(!database_exists(&admin, "failed_fixture").await);
}
#[tokio::test]
async fn cleanup_after_cancellation() {
    let admin_url = postgres_url();
    let (admin, _driver) = connect_client(&admin_url).await;
    let mut generator = FixedName("cancelled_fixture".to_owned());
    let mut task = PostgresFixture::provision_with_name_generator(
        Some(&admin_url),
        &FixtureSeed::default(),
        &mut generator,
    );
    let mut future = Box::pin(task.resolve());
    poll_fn(|context| {
        assert!(future.as_mut().poll(context).is_pending());
        Poll::Ready(())
    })
    .await;
    timeout(Duration::from_secs(20), async {
        while !database_exists(&admin, "cancelled_fixture").await {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    drop(future);
    task.close().await.unwrap();
    assert!(!database_exists(&admin, "cancelled_fixture").await);
}
#[tokio::test]
async fn cleanup_after_unclaimed_result() {
    let admin_url = postgres_url();
    let (admin, _driver) = connect_client(&admin_url).await;
    let mut generator = FixedName("unclaimed_fixture".to_owned());
    let task = PostgresFixture::provision_with_name_generator(
        Some(&admin_url),
        &FixtureSeed::default(),
        &mut generator,
    );
    task.close().await.unwrap();
    assert!(!database_exists(&admin, "unclaimed_fixture").await);
}

pub(crate) struct FixedName(pub(crate) String);

impl DatabaseNameGenerator for FixedName {
    fn next_name(&mut self) -> String {
        self.0.clone()
    }
}
#[tokio::test]
async fn concurrent_fixture_roles_do_not_leak() {
    let admin_url = postgres_url();
    let mut first_task = PostgresFixture::provision_with_name_generator(
        Some(&admin_url),
        &fixture_seed("first", "first-token"),
        &mut RandomDatabaseName,
    );
    let mut second_task = PostgresFixture::provision_with_name_generator(
        Some(&admin_url),
        &fixture_seed("second", "second-token"),
        &mut RandomDatabaseName,
    );
    let first = first_task.resolve().await.unwrap();
    let second = second_task.resolve().await.unwrap();
    let statement = "SELECT user_id FROM \"LiteLLM_UserTable\"";
    assert_eq!(fixture_scalar::<String>(&first, statement).await, "first");
    assert_eq!(fixture_scalar::<String>(&second, statement).await, "second");
    first.close_async().await.unwrap();
    second.close_async().await.unwrap();
}
pub(crate) async fn configured_fixture(
    admin_url: &SecretString,
    seed: &FixtureSeed,
) -> PostgresFixture {
    PostgresFixture::provision_with_name_generator(Some(admin_url), seed, &mut RandomDatabaseName)
        .resolve()
        .await
        .unwrap()
}
pub(crate) async fn fixture_scalar<T>(fixture: &PostgresFixture, statement: &str) -> T
where
    T: FromSqlOwned,
{
    let (client, mut driver) = connect_client(&fixture.options.url).await;
    let row = client.query_one(statement, &[]).await.unwrap();
    drop(client);
    driver.join_next().await.unwrap().unwrap();
    row.get(0)
}
fn membership_seed() -> FixtureSeed {
    let mut seed = fixture_seed("user", "token");
    seed.teams.push(TeamRow {
        team_id: "team".to_owned(),
        team_alias: None,
        models: Vec::new(),
        access_group_ids: Vec::new(),
        metadata: BTreeMap::new(),
    });
    seed.memberships.push(Membership {
        user_id: "user".to_owned(),
        team_id: "team".to_owned(),
        budget_id: None,
    });
    seed
}
fn organization_membership_seed() -> FixtureSeed {
    let mut seed = fixture_seed("org-admin-user", "org-admin-token");
    seed.users.push(UserRow {
        user_id: "org-member".to_owned(),
        user_email: None,
        models: Vec::new(),
    });
    seed.budgets
        .push(budget_row("org-budget", "org-admin-user", None));
    seed.finops = Some(FinOpsSeed {
        organizations: vec![OrganizationRow {
            organization_id: "org".to_owned(),
            organization_alias: "Org".to_owned(),
            budget_id: "org-budget".to_owned(),
            created_by: "org-admin-user".to_owned(),
            updated_by: "org-admin-user".to_owned(),
            models: Vec::new(),
        }],
        key_metadata: Vec::new(),
        daily_usage: Vec::new(),
        config_rows: Vec::new(),
    });
    seed.organization_memberships
        .push(OrganizationMembershipRow {
            user_id: "org-admin-user".to_owned(),
            organization_id: "org".to_owned(),
            user_role: Some(CallerRole::OrgAdmin),
        });
    seed.organization_memberships
        .push(OrganizationMembershipRow {
            user_id: "org-member".to_owned(),
            organization_id: "org".to_owned(),
            user_role: None,
        });
    seed
}
#[tokio::test]
async fn organization_memberships_write_their_role() {
    let seed = organization_membership_seed();
    let admin_url = postgres_url();
    let fixture = configured_fixture(&admin_url, &seed).await;
    let with_role =
        "SELECT count(*) FROM \"LiteLLM_OrganizationMembership\" WHERE \"user_role\" = 'org_admin'";
    assert_eq!(fixture_scalar::<i64>(&fixture, with_role).await, 1);
    let without_role =
        "SELECT count(*) FROM \"LiteLLM_OrganizationMembership\" WHERE \"user_role\" IS NULL";
    assert_eq!(fixture_scalar::<i64>(&fixture, without_role).await, 1);
    fixture.close_async().await.unwrap();
}
#[test]
fn connection_credentials_redacted() {
    let source = configured_options(Some(&url("postgresql://user:secret@localhost/db"))).unwrap();
    assert!(!format!("{source:?}").contains("secret"));
    let seed = fixture_seed("user", "secret-token");
    assert!(!format!("{seed:?}").contains("secret-token"));
}

#[tokio::test]
async fn unreachable_configured_url_fails() {
    let mut generator = RandomDatabaseName;
    let result = PostgresFixture::provision_with_name_generator(
        Some(&url("postgresql://u:p@127.0.0.1:1/db")),
        &FixtureSeed::default(),
        &mut generator,
    )
    .resolve()
    .await;
    assert!(matches!(result, Err(FixtureError::Connect(_))));
}

#[derive(Debug, Clone, Copy)]
enum DuplicateSeed {
    Member,
    Grant,
}

#[rstest]
#[case::user(DuplicateSeed::Member, "user")]
#[case::key(DuplicateSeed::Member, "key")]
#[case::membership(DuplicateSeed::Member, "membership")]
#[case::project(DuplicateSeed::Grant, "project")]
#[case::access_group_id(DuplicateSeed::Grant, "access group id")]
#[case::access_group_name(DuplicateSeed::Grant, "access group name")]
fn duplicate_identities_fail(#[case] base: DuplicateSeed, #[case] kind: &str) {
    let mut seed = match base {
        DuplicateSeed::Member => membership_seed(),
        DuplicateSeed::Grant => grant_seed(),
    };
    match kind {
        "user" => seed.users.extend_from_within(..),
        "key" => seed.keys.extend_from_within(..),
        "membership" => seed.memberships.extend_from_within(..),
        "project" => seed.projects.extend_from_within(..),
        "access group id" => seed.access_groups.extend_from_within(..),
        "access group name" => seed.access_groups.push(AccessGroupRow {
            access_group_id: "other-group".to_owned(),
            access_group_name: "Key Group".to_owned(),
            access_model_names: Vec::new(),
        }),
        _ => panic!("unknown identity"),
    }
    assert!(matches!(
        seed.validate(),
        Err(FixtureError::DuplicateIdentity { .. })
    ));
}

fn grant_seed() -> FixtureSeed {
    let mut seed = membership_seed();
    seed.projects.push(ProjectRow {
        project_id: "project".to_owned(),
        models: Vec::new(),
        created_by: "user".to_owned(),
        updated_by: "user".to_owned(),
    });
    seed.access_groups.push(AccessGroupRow {
        access_group_id: "key-group".to_owned(),
        access_group_name: "Key Group".to_owned(),
        access_model_names: Vec::new(),
    });
    seed.access_groups.push(AccessGroupRow {
        access_group_id: "team-group".to_owned(),
        access_group_name: "Team Group".to_owned(),
        access_model_names: Vec::new(),
    });
    seed.budgets.push(budget_row("budget", "user", None));
    seed.keys[0].project_id = Some("project".to_owned());
    seed.keys[0].access_group_ids = vec!["key-group".to_owned()];
    seed.teams[0].access_group_ids = vec!["team-group".to_owned()];
    seed.memberships[0].budget_id = Some("budget".to_owned());
    seed
}

#[test]
fn grant_seed_validates() {
    grant_seed().validate().unwrap();
}

#[rstest]
#[case::key_project("key", "project", "project")]
#[case::key_access_group("key", "access group", "key-group")]
#[case::team_access_group("team", "access group", "team-group")]
#[case::membership_budget("membership", "budget", "budget")]
fn missing_grant_reference_fails(
    #[case] relation: &str,
    #[case] kind: &str,
    #[case] identity: &str,
) {
    let mut seed = grant_seed();
    match kind {
        "project" => seed.projects.clear(),
        "budget" => seed.budgets.clear(),
        "access group" => {
            let index = seed
                .access_groups
                .iter()
                .position(|row| row.access_group_id == identity)
                .unwrap();
            seed.access_groups.remove(index);
        }
        _ => panic!("unknown reference"),
    }
    assert!(matches!(
        seed.validate(),
        Err(FixtureError::MissingReference {
            relation: actual_relation,
            kind: actual_kind,
            identity: actual_identity,
        }) if actual_relation == relation && actual_kind == kind && actual_identity == identity
    ));
}

#[test]
fn missing_principal_reference_fails() {
    let mut no_user = fixture_seed("user", "token");
    no_user.users.clear();
    let Err(FixtureError::MissingReference {
        relation: user_relation,
        kind: user_kind,
        identity: user_identity,
    }) = no_user.validate()
    else {
        panic!("a key whose user is missing must fail validation");
    };
    assert_eq!(
        (user_relation, user_kind, user_identity.as_str()),
        ("key", "principal", "user")
    );
    let mut no_team = fixture_seed("user", "token");
    no_team.keys[0].team_id = Some("team".to_owned());
    let Err(FixtureError::MissingReference {
        relation: team_relation,
        kind: team_kind,
        identity: team_identity,
    }) = no_team.validate()
    else {
        panic!("a key whose team is missing must fail validation");
    };
    assert_eq!(
        (team_relation, team_kind, team_identity.as_str()),
        ("key", "team", "team")
    );
}

const BUDGET_ROWS: &str = "SELECT string_agg(concat_ws('|', \"budget_id\", \"max_budget\"::text, coalesce(\"soft_budget\"::text, '<null>')), ',' ORDER BY \"budget_id\") FROM \"LiteLLM_BudgetTable\"";

fn budget_row(budget_id: &str, user_id: &str, soft_budget: Option<Decimal>) -> BudgetRow {
    BudgetRow {
        budget_id: budget_id.to_owned(),
        user_id: user_id.to_owned(),
        max_budget: Some(Decimal::new(6, 0)),
        soft_budget,
        allowed_models: Vec::new(),
    }
}

fn seeded_budget_fixture(runtime: &Runtime, admin_url: &SecretString) -> PostgresFixture {
    let mut seed = fixture_seed("budget-user", "budget-token");
    seed.budgets.push(budget_row(
        "budget-with",
        "budget-user",
        Some(Decimal::new(3, 0)),
    ));
    seed.budgets
        .push(budget_row("budget-without", "budget-user", None));
    runtime
        .block_on(async {
            PostgresFixture::provision_with_name_generator(
                Some(admin_url),
                &seed,
                &mut RandomDatabaseName,
            )
            .resolve()
            .await
        })
        .unwrap()
}

fn budget_rows(runtime: &Runtime, fixture: &PostgresFixture) -> String {
    runtime.block_on(fixture_scalar::<String>(fixture, BUDGET_ROWS))
}

#[test]
fn budget_rows_write_soft_budget() {
    let admin_url = postgres_url();
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    let seeded = seeded_budget_fixture(&runtime, &admin_url);
    assert_eq!(
        budget_rows(&runtime, &seeded),
        "budget-with|6|3,budget-without|6|<null>"
    );
    seeded.close().unwrap();
    let setup_fixture = runtime
        .block_on(async {
            PostgresFixture::provision_with_statements(Some(&admin_url), Vec::new())
                .resolve()
                .await
        })
        .unwrap();
    let mut setup = ScenarioSetup::default();
    setup.users.push(UserRow {
        user_id: "setup-user".to_owned(),
        user_email: None,
        models: Vec::new(),
    });
    setup.budgets.push(budget_row(
        "budget-setup",
        "setup-user",
        Some(Decimal::new(3, 0)),
    ));
    apply_setup(&setup_fixture.options, &setup).unwrap();
    assert_eq!(budget_rows(&runtime, &setup_fixture), "budget-setup|6|3");
    setup_fixture.close().unwrap();
}

fn jwt_mapping_row(user_id: &str, subject: &str) -> JwtMappingRow {
    JwtMappingRow {
        subject: subject.to_owned(),
        user_id: user_id.to_owned(),
        jwt_claim_name: "sub".to_owned(),
        jwt_issuer: String::new(),
        is_active: true,
    }
}

#[tokio::test]
async fn jwt_mapping_rows_write_claim_name_and_state() {
    let mut seed = fixture_seed("mapping-user", "mapping-token");
    seed.jwt_mappings.push(JwtMappingRow {
        subject: "user-1".to_owned(),
        user_id: "mapping-user".to_owned(),
        jwt_claim_name: "role".to_owned(),
        jwt_issuer: "https://issuer.example".to_owned(),
        is_active: false,
    });
    let admin_url = postgres_url();
    let fixture = configured_fixture(&admin_url, &seed).await;
    let row = "SELECT concat_ws('|', \"jwt_issuer\", \"jwt_claim_name\", \"jwt_claim_value\", \"is_active\"::text, \"token\") FROM \"LiteLLM_JWTKeyMapping\"";
    assert_eq!(
        fixture_scalar::<String>(&fixture, row).await,
        format!(
            "https://issuer.example|role|user-1|false|{}",
            FixtureSeed::key_hash("mapping-token")
        )
    );
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn seeds_without_mappings_keep_the_baseline_schema() {
    let admin_url = postgres_url();
    let fixture = configured_fixture(&admin_url, &fixture_seed("plain-user", "plain-token")).await;
    let table = "SELECT to_regclass('\"LiteLLM_JWTKeyMapping\"') IS NULL";
    assert!(fixture_scalar::<bool>(&fixture, table).await);
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn jwt_mapping_without_an_owner_key_fails() {
    let mut seed = fixture_seed("key-owner", "owner-token");
    seed.users.push(UserRow {
        user_id: "keyless".to_owned(),
        user_email: None,
        models: Vec::new(),
    });
    seed.jwt_mappings.push(jwt_mapping_row("keyless", "user-1"));
    let admin_url = postgres_url();
    let result = PostgresFixture::provision_with_name_generator(
        Some(&admin_url),
        &seed,
        &mut RandomDatabaseName,
    )
    .resolve()
    .await;
    assert!(matches!(
        result,
        Err(FixtureError::MissingReference {
            relation: "JWT mapping",
            kind: "key",
            ..
        })
    ));
}

#[test]
fn jwt_mappings_are_unique_per_claim_scope() {
    let mut seed = fixture_seed("mapping-user", "mapping-token");
    seed.jwt_mappings
        .push(jwt_mapping_row("mapping-user", "user-1"));
    seed.validate().unwrap();
    seed.jwt_mappings
        .push(jwt_mapping_row("mapping-user", "user-1"));
    assert!(matches!(
        seed.validate(),
        Err(FixtureError::DuplicateIdentity {
            kind: "JWT mapping",
            ..
        })
    ));
    let duplicate = seed.jwt_mappings.pop().unwrap();
    seed.jwt_mappings.push(JwtMappingRow {
        jwt_issuer: "https://issuer.example".to_owned(),
        ..duplicate
    });
    seed.validate().unwrap();
    let mut renamed = jwt_mapping_row("mapping-user", "user-1");
    renamed.jwt_claim_name = "role".to_owned();
    seed.jwt_mappings.push(renamed);
    seed.validate().unwrap();
    let mut other_subject = jwt_mapping_row("mapping-user", "user-2");
    other_subject.jwt_claim_name = "role".to_owned();
    seed.jwt_mappings.push(other_subject);
    seed.validate().unwrap();
}

#[tokio::test]
async fn config_overrides_store_a_json_null_value_on_the_pinned_schema() {
    let parsed: DatabaseFixture = serde_json::from_str(
        r#"{"seed": {"config_overrides": {"hashicorp_vault": null, "cyberark": {"cyberark_account": "demo"}}}}"#,
    )
    .unwrap();
    let fixture = configured_fixture(&postgres_url(), &parsed.seed).await;
    let rows = "SELECT string_agg(concat_ws('|', \"config_type\", jsonb_typeof(\"config_value\"), \"config_value\"->>'cyberark_account'), ',' ORDER BY \"config_type\") FROM \"LiteLLM_ConfigOverrides\"";
    assert_eq!(
        fixture_scalar::<String>(&fixture, rows).await,
        "cyberark|object|demo,hashicorp_vault|null"
    );
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn ui_settings_rows_store_their_json_value_on_the_pinned_schema() {
    let parsed: DatabaseFixture = serde_json::from_str(
        r#"{"seed": {"ui_settings": {"user_banner": {"enabled": true, "message": "   "}}}}"#,
    )
    .unwrap();
    let fixture = configured_fixture(&postgres_url(), &parsed.seed).await;
    let rows = "SELECT string_agg(concat_ws('|', \"id\", jsonb_typeof(\"ui_settings\"), \"ui_settings\"->>'message'), ',') FROM \"LiteLLM_UISettings\"";
    assert_eq!(
        fixture_scalar::<String>(&fixture, rows).await,
        "user_banner|object|   "
    );
    fixture.close_async().await.unwrap();
}
