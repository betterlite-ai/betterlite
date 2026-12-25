use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::member_row_write::Settings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::{DbSession, PostgresStore};
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::types::ToSql;
use tokio_postgres::{Config, NoTls};
use tokio_util::task::TaskTracker;
use tracing::Level;

use super::super::error::ScimRosterSyncError;
use super::RosterWrites;
use super::support::{Fixture, capture, fixture};
use crate::key_archive::clock::SystemArchiveClock;
use crate::member_identity::tables::PostgresMemberIdentity;
use crate::member_row_write::error::MemberRowWriteError;
use crate::member_row_write::ports::{MemberBudgetRequest, MemberBudgetSelection};
use crate::team_member_add_service::MEMBER_ADD_TX_TIMEOUT;
use crate::team_member_delete::postgres::{MEMBER_TX_TIMEOUT, PostgresMemberDelete};
use crate::team_member_resets::postgres::PostgresMemberResets;
use crate::team_member_writes::postgres::PostgresMemberAdd;

const ROSTER_USER_A: &str = r#"[{"user_id":"test-user-a","role":"user"}]"#;
const EMPTY_ROSTER: &str = "[]";
const INSERT_TEAM: &str = r#"INSERT INTO "LiteLLM_TeamTable" ("team_id", "members_with_roles") VALUES ($1, $2::text::jsonb)"#;
const INSERT_MEMBERSHIP: &str =
    r#"INSERT INTO "LiteLLM_TeamMembership" ("user_id", "team_id") VALUES ($1, $2)"#;
const SELECT_ROSTER: &str =
    r#"SELECT "members_with_roles"::TEXT FROM "LiteLLM_TeamTable" WHERE "team_id" = $1"#;
const SELECT_MEMBERSHIP: &str = r#"SELECT EXISTS (SELECT 1 FROM "LiteLLM_TeamMembership" WHERE "team_id" = $1 AND "user_id" = $2)"#;
const SELECT_USER: &str =
    r#"SELECT EXISTS (SELECT 1 FROM "LiteLLM_UserTable" WHERE "user_id" = $1)"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct Harness {
    fixture: PostgresFixture,
    pool: Pool,
    store: Arc<PostgresStore>,
    settings: Settings,
    availability: Availability,
    selection: NoSelection,
    support: Fixture,
}

impl Harness {
    async fn open() -> Self {
        let url = Environment::parse_from(["scim-roster-writes-tests"])
            .url
            .map(SecretString::from);
        // the team read selects columns the pinned LiteLLM schema carries and the short baseline lacks
        let statements = pinned_schema::statements()
            .await
            .expect("the pinned schema statements");
        let mut provisioning = PostgresFixture::provision_with_statements(url.as_ref(), statements);
        let postgres = provisioning.resolve().await.unwrap();
        let config: Config = postgres.options.url.expose_secret().parse().unwrap();
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(4)
            .build()
            .unwrap();
        let store = Arc::new(PostgresStore {
            pool: Some(pool.clone()),
        });
        Self {
            fixture: postgres,
            pool,
            store,
            settings: Settings::default(),
            availability: Availability::default(),
            selection: NoSelection,
            support: fixture(),
        }
    }

    async fn close(self) {
        self.pool.close();
        self.fixture.close_async().await.unwrap();
    }

    async fn exec(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) {
        let client = self.pool.get().await.unwrap();
        client.execute(sql, params).await.unwrap();
    }

    async fn flag(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> bool {
        let client = self.pool.get().await.unwrap();
        client.query_one(sql, params).await.unwrap().get(0)
    }

    async fn json(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> JsonValue {
        let client = self.pool.get().await.unwrap();
        let text: String = client.query_one(sql, params).await.unwrap().get(0);
        serde_json::from_str(&text).unwrap()
    }

    async fn seed_team(&self, team_id: &str, roster: &str) {
        self.exec(INSERT_TEAM, &[&team_id, &roster]).await;
    }

    async fn seed_membership(&self, team_id: &str, user_id: &str) {
        self.exec(INSERT_MEMBERSHIP, &[&user_id, &team_id]).await;
    }

    async fn roster(&self, team_id: &str) -> Vec<String> {
        let value = self.json(SELECT_ROSTER, &[&team_id]).await;
        let entries = value.as_array().cloned().unwrap_or_default();
        entries
            .iter()
            .filter_map(|entry| {
                entry
                    .get("user_id")
                    .and_then(JsonValue::as_str)
                    .map(str::to_owned)
            })
            .collect()
    }

    async fn has_membership(&self, team_id: &str, user_id: &str) -> bool {
        self.flag(SELECT_MEMBERSHIP, &[&team_id, &user_id]).await
    }

    async fn patch(
        &self,
        user_id: &str,
        teams_to_add: &[String],
        teams_to_remove: &[String],
        raise_on_error: bool,
    ) -> Result<(), ScimRosterSyncError> {
        let identity = PostgresMemberIdentity {
            store: self.store.as_ref(),
        };
        let resets = PostgresMemberResets::new(
            &RoutedStores::writer_only(Arc::clone(&self.store)),
            5.0,
            TaskTracker::new(),
        );
        let add_session = PostgresMemberAdd {
            client: PrismaClient {
                writer: self.store.as_ref(),
                reader: self.store.as_ref(),
                availability: &self.availability,
            },
            settings: &self.settings,
            params: None,
            budget: &self.selection,
            timeout: MEMBER_ADD_TX_TIMEOUT,
        };
        let clock = SystemArchiveClock;
        let delete_session = PostgresMemberDelete {
            store: self.store.as_ref(),
            clock: &clock,
            timeout: MEMBER_TX_TIMEOUT,
        };
        let service = self
            .support
            .write_service(&identity, &resets, &add_session, &delete_session);
        let batch = RosterWrites { writes: &service };
        batch
            .patch_team_membership(user_id, teams_to_add, teams_to_remove, raise_on_error)
            .await
    }
}

struct NoSelection;

#[async_trait]
impl MemberBudgetSelection for NoSelection {
    async fn resolve<'call>(
        &self,
        _request: &'call MemberBudgetRequest<'call>,
        _session: Option<&'call DbSession<'call>>,
    ) -> Result<Option<String>, MemberRowWriteError> {
        Ok(None)
    }
}

#[tokio::test]
async fn patch_adds_to_two_teams_and_removes_from_a_third() {
    let harness = Harness::open().await;
    harness.seed_team("test-team-a", EMPTY_ROSTER).await;
    harness.seed_team("test-team-b", EMPTY_ROSTER).await;
    harness.seed_team("test-team-c", ROSTER_USER_A).await;
    harness.seed_membership("test-team-c", "test-user-a").await;
    let teams_to_add = vec![String::from("test-team-a"), String::from("test-team-b")];
    let teams_to_remove = vec![String::from("test-team-c")];
    harness
        .patch("test-user-a", &teams_to_add, &teams_to_remove, false)
        .await
        .unwrap();
    assert_eq!(
        harness.roster("test-team-a").await,
        vec![String::from("test-user-a")]
    );
    assert_eq!(
        harness.roster("test-team-b").await,
        vec![String::from("test-user-a")]
    );
    assert!(harness.roster("test-team-c").await.is_empty());
    let roster_a = harness.json(SELECT_ROSTER, &[&"test-team-a"]).await;
    assert_eq!(roster_a[0]["role"], JsonValue::String(String::from("user")));
    assert!(harness.has_membership("test-team-a", "test-user-a").await);
    assert!(harness.has_membership("test-team-b", "test-user-a").await);
    assert!(!harness.has_membership("test-team-c", "test-user-a").await);
    assert!(harness.flag(SELECT_USER, &[&"test-user-a"]).await);
    harness.close().await;
}

#[tokio::test]
async fn an_existing_member_and_an_absent_one_are_no_ops_with_the_debug_lines() {
    let (captured, _guard) = capture(Level::DEBUG);
    let harness = Harness::open().await;
    harness.seed_team("test-team-a", ROSTER_USER_A).await;
    harness.seed_team("test-team-b", EMPTY_ROSTER).await;
    harness
        .patch(
            "test-user-a",
            &[String::from("test-team-a")],
            &[String::from("test-team-b")],
            true,
        )
        .await
        .unwrap();
    let logs = captured.contents();
    assert!(
        logs.contains("User test-user-a is already in team test-team-a, skipping add"),
        "{logs}"
    );
    assert!(
        logs.contains("User test-user-a is not in team test-team-b, skipping remove"),
        "{logs}"
    );
    assert_eq!(
        harness.roster("test-team-a").await,
        vec![String::from("test-user-a")]
    );
    harness.close().await;
}

#[tokio::test]
async fn a_failed_add_does_not_stop_the_remove_after_it() {
    let (captured, _guard) = capture(Level::DEBUG);
    let harness = Harness::open().await;
    harness.seed_team("test-team-c", ROSTER_USER_A).await;
    harness.seed_membership("test-team-c", "test-user-a").await;
    harness
        .patch(
            "test-user-a",
            &[String::from("test-team-missing")],
            &[String::from("test-team-c")],
            false,
        )
        .await
        .unwrap();
    assert!(harness.roster("test-team-c").await.is_empty());
    assert!(!harness.has_membership("test-team-c", "test-user-a").await);
    assert!(
        captured
            .contents()
            .contains("SCIM roster write failed (add test-user-a to test-team-missing):"),
        "{}",
        captured.contents()
    );
    harness.close().await;
}

#[tokio::test]
async fn raise_on_error_names_every_failed_write_and_the_attempted_count() {
    let harness = Harness::open().await;
    harness.seed_team("test-team-b", ROSTER_USER_A).await;
    harness.seed_membership("test-team-b", "test-user-a").await;
    let error = harness
        .patch(
            "test-user-a",
            &[String::from("test-team-missing")],
            &[String::from("test-team-b")],
            true,
        )
        .await
        .unwrap_err();
    assert_eq!(error.attempted, 2);
    assert_eq!(error.failures.len(), 1);
    assert_eq!(error.status_code(), 404);
    assert!(harness.roster("test-team-b").await.is_empty());
    assert!(!harness.has_membership("test-team-b", "test-user-a").await);
    let description = &error.failures[0].description;
    assert!(
        description.starts_with("add test-user-a to test-team-missing: "),
        "{description}"
    );
    let text = error.message();
    assert!(
        text.starts_with(
            "SCIM roster sync failed on 1 of 2 team membership writes, leaving the roster partially updated. Retry the push to reconcile it. Failed writes: add test-user-a to test-team-missing: "
        ),
        "{text}"
    );
    harness.close().await;
}

#[tokio::test]
async fn a_unanimous_batch_keeps_its_status() {
    let harness = Harness::open().await;
    let error = harness
        .patch(
            "test-user-a",
            &[
                String::from("test-team-missing-a"),
                String::from("test-team-missing-b"),
            ],
            &[],
            true,
        )
        .await
        .unwrap_err();
    assert_eq!(error.attempted, 2);
    assert_eq!(error.failures.len(), 2);
    assert!(
        error
            .failures
            .iter()
            .all(|failure| failure.status_code == 404)
    );
    assert_eq!(error.status_code(), 404);
    harness.close().await;
}

#[tokio::test]
async fn a_mixed_batch_reports_five_hundred() {
    let harness = Harness::open().await;
    let error = harness
        .patch(
            "test-user-a",
            &[String::from("test-team-missing")],
            &[String::from("test-team-absent")],
            true,
        )
        .await
        .unwrap_err();
    assert_eq!(error.attempted, 2);
    assert_eq!(error.failures.len(), 2);
    assert_eq!(error.failures[0].status_code, 404);
    assert_eq!(error.failures[1].status_code, 400);
    assert_eq!(error.status_code(), 500);
    harness.close().await;
}
