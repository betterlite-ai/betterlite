use std::collections::BTreeMap;
use std::sync::Mutex;

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMBudgetTableFull};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_rows::access_group::AccessGroupTable;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

use crate::team_info::{
    MemberBudgetSource, NoSpendCache, PostgresTeamInfoStore, TeamInfoStore, TeamInfoStoreError,
    UserRow,
};

use super::support::{OrgRolesFake, access, auth, run_store, settings};

const HYDRATION_SEED: &str = r#"
INSERT INTO "LiteLLM_TeamTable" (team_id, members_with_roles) VALUES
    ('t1', '[{"user_id":"u2","role":"user"},{"user_id":"u1","role":"admin"},{"user_id":"u2","role":"user"}]'::jsonb);
INSERT INTO "LiteLLM_UserTable" (user_id, user_email, user_alias) VALUES
    ('u1', 'one@example.com', 'One'),
    ('u2', 'two@example.com', 'Two'),
    ('u3', 'three@example.com', 'Three');
"#;

const BUDGET_SEED: &str = r#"
INSERT INTO "LiteLLM_TeamTable" (team_id, members_with_roles, metadata) VALUES
    ('t1', '[]'::jsonb, '{"team_member_budget_id":"missing"}'::jsonb),
    ('t2', '[]'::jsonb, '{"team_member_budget_id":"b2"}'::jsonb);
INSERT INTO "LiteLLM_BudgetTable" (budget_id, created_by, updated_by) VALUES ('b2', 'test', 'test');
INSERT INTO "LiteLLM_TeamMembership" (user_id, team_id) VALUES ('u1', 't1');
INSERT INTO "LiteLLM_TeamMembership" (user_id, team_id, budget_id) VALUES ('u2', 't2', 'b2');
"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct Fixture {
    postgres: PostgresFixture,
    store: PostgresStore,
    availability: Availability,
}

impl Fixture {
    async fn start(seed: &str) -> Self {
        let url = Environment::parse_from(["team-info-tests"])
            .url
            .map(SecretString::from);
        let statements =
            catalog_statements(&PACKAGED_CATALOGS).expect("the packaged catalog parses");
        let postgres = PostgresFixture::provision_with_statements(url.as_ref(), statements)
            .resolve()
            .await
            .expect("the fixture database starts");
        let manager = Manager::new(
            postgres
                .options
                .url
                .expose_secret()
                .parse()
                .expect("the fixture URL parses"),
            NoTls,
        );
        let pool = Pool::builder(manager)
            .max_size(2)
            .build()
            .expect("the fixture pool builds");
        pool.get()
            .await
            .expect("a fixture connection")
            .batch_execute(seed)
            .await
            .expect("the seed commits");
        Self {
            postgres,
            store: PostgresStore { pool: Some(pool) },
            availability: Availability::default(),
        }
    }

    async fn close(self) {
        if let Some(pool) = self.store.pool.as_ref() {
            pool.close();
        }
        self.postgres
            .close_async()
            .await
            .expect("the fixture database stops");
    }
}

struct RecordingUsers<'store> {
    inner: PostgresTeamInfoStore<'store>,
    calls: Mutex<Vec<Vec<String>>>,
}

impl RecordingUsers<'_> {
    fn recorded(&self) -> Vec<Vec<String>> {
        self.calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl TeamInfoStore for RecordingUsers<'_> {
    async fn team(&self, team_id: &str) -> Result<Option<JsonData>, TeamInfoStoreError> {
        self.inner.team(team_id).await
    }

    async fn keys(
        &self,
        team_id: &str,
        limit: Option<i64>,
    ) -> Result<Vec<LiteLLMVerificationToken>, TeamInfoStoreError> {
        self.inner.keys(team_id, limit).await
    }

    async fn memberships(
        &self,
        team_id: &str,
    ) -> Result<Vec<LiteLLMTeamMembership>, TeamInfoStoreError> {
        self.inner.memberships(team_id).await
    }

    async fn budget(
        &self,
        budget_id: &str,
    ) -> Result<Option<LiteLLMBudgetTableFull>, TeamInfoStoreError> {
        self.inner.budget(budget_id).await
    }

    async fn users(&self, user_ids: &[String]) -> Result<Vec<UserRow>, TeamInfoStoreError> {
        self.calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(user_ids.to_vec());
        self.inner.users(user_ids).await
    }

    async fn access_groups(
        &self,
        ids: &[String],
    ) -> Result<BTreeMap<String, AccessGroupTable>, TeamInfoStoreError> {
        self.inner.access_groups(ids).await
    }
}

#[tokio::test]
async fn member_hydration_reads_every_id_once() {
    let fixture = Fixture::start(HYDRATION_SEED).await;
    let recording = RecordingUsers {
        inner: PostgresTeamInfoStore {
            store: &fixture.store,
            availability: &fixture.availability,
        },
        calls: Mutex::new(Vec::new()),
    };
    let caller = auth(super::ADMIN);
    let roles = OrgRolesFake::new(&[]);
    let team_access = access(&roles);
    let general_settings = settings(None);
    let response = run_store(
        Some(&recording),
        Some("t1"),
        None,
        &caller,
        &team_access,
        &general_settings,
        None::<&NoSpendCache>,
    )
    .await
    .expect("the seeded team reads");
    let members: Vec<(Option<&str>, Option<&str>, Option<&str>)> = response
        .team_info
        .members_with_roles
        .iter()
        .map(|member| {
            (
                member.user_id.as_deref(),
                member.user_email.as_deref(),
                member.user_alias.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        members,
        [
            (Some("u2"), Some("two@example.com"), Some("Two")),
            (Some("u1"), Some("one@example.com"), Some("One")),
            (Some("u2"), Some("two@example.com"), Some("Two")),
        ]
    );
    assert_eq!(
        recording.recorded(),
        [vec![String::from("u1"), String::from("u2")]]
    );
    drop(recording);
    fixture.close().await;
}

#[tokio::test]
async fn default_budget_missing_row_keeps_the_team() {
    let fixture = Fixture::start(BUDGET_SEED).await;
    let store = PostgresTeamInfoStore {
        store: &fixture.store,
        availability: &fixture.availability,
    };
    let caller = auth(super::ADMIN);
    let roles = OrgRolesFake::new(&[]);
    let team_access = access(&roles);
    let general_settings = settings(None);
    let missing = run_store(
        Some(&store),
        Some("t1"),
        None,
        &caller,
        &team_access,
        &general_settings,
        None::<&NoSpendCache>,
    )
    .await
    .expect("a team whose default budget row is gone still reads");
    assert!(missing.team_info.team_member_budget_table.is_none());
    assert_eq!(missing.team_memberships.len(), 1);
    assert_eq!(missing.team_memberships[0].user_id, "u1");
    assert_eq!(
        missing.team_memberships[0].budget_source,
        MemberBudgetSource::NoBudget
    );
    let found = run_store(
        Some(&store),
        Some("t2"),
        None,
        &caller,
        &team_access,
        &general_settings,
        None::<&NoSpendCache>,
    )
    .await
    .expect("a team whose default budget row exists reads");
    let table = found
        .team_info
        .team_member_budget_table
        .as_ref()
        .expect("the budget row is attached");
    assert_eq!(table.budget.budget_id.as_deref(), Some("b2"));
    assert_eq!(
        found.team_memberships[0].budget_source,
        MemberBudgetSource::TeamDefault
    );
    drop(store);
    fixture.close().await;
}
