use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::sections::member_row_write::Settings;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::{DbSession, PostgresStore};
use betterlite_db::team_rows::member::MemberRole;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::sql::BASELINE;
use clap::Parser;
use deadpool_postgres::{Client, Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::types::ToSql;
use tokio_postgres::{Config, NoTls};

use super::support::proxy_admin;
use crate::member_request_contracts::members::TeamMemberAddRequest;
use crate::member_row_write::error::MemberRowWriteError;
use crate::member_row_write::ports::{MemberBudgetRequest, MemberBudgetSelection};
use crate::team_member_writes::error::MemberWriteError;
use crate::team_member_writes::ports::{
    MemberAdditionResult, MemberBudgetUpsert, MemberBudgetWrite, MemberUpdatePlan,
};
use crate::team_member_writes::postgres::{PostgresMemberAdd, PostgresMemberUpdate};

const ROSTER_U1: &str = r#"[{"role":"user","user_id":"u1"}]"#;

const INSERT_TEAM: &str = r#"INSERT INTO "LiteLLM_TeamTable" ("team_id", "members_with_roles") VALUES ($1, to_jsonb($2::TEXT))"#;
const INSERT_USER: &str =
    r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "user_email", "teams") VALUES ($1, $2, $3)"#;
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
    store: PostgresStore,
    availability: Availability,
}

impl Harness {
    async fn open() -> Self {
        let url = Environment::parse_from(["team-member-writes-tests"])
            .url
            .map(SecretString::from);
        let mut task =
            PostgresFixture::provision_with_statements(url.as_ref(), vec![BASELINE.to_owned()]);
        let fixture = task.resolve().await.unwrap();
        let config: Config = fixture.options.url.expose_secret().parse().unwrap();
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(4)
            .build()
            .unwrap();
        let store = PostgresStore {
            pool: Some(pool.clone()),
        };
        Self {
            fixture,
            pool,
            store,
            availability: Availability::default(),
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

    async fn json(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> JsonData {
        let client = self.pool.get().await.unwrap();
        let text: String = client.query_one(sql, params).await.unwrap().get(0);
        serde_json::from_str(&text).unwrap()
    }

    async fn seed_team(&self, team_id: &str, roster: &str) {
        self.exec(INSERT_TEAM, &[&team_id, &roster]).await;
    }

    async fn seed_user(&self, user_id: &str, email: Option<&str>) {
        let teams: Vec<String> = Vec::new();
        let params: [&(dyn ToSql + Sync); 3] = [&user_id, &email, &teams];
        self.exec(INSERT_USER, &params).await;
    }

    async fn decode_team(&self, team_id: &str) -> LiteLLMTeamTable {
        let session = PostgresMemberUpdate {
            store: &self.store,
            timeout: Duration::from_secs(5),
        };
        session.find_team(team_id).await.unwrap().unwrap()
    }

    async fn add_member(&self, team_id: &str, user_id: &str) -> MemberAdditionResult {
        let client = PrismaClient {
            writer: &self.store,
            reader: &self.store,
            availability: &self.availability,
        };
        let settings = Settings::default();
        let selection = NoSelection;
        let session = PostgresMemberAdd {
            client,
            settings: &settings,
            params: None,
            budget: &selection,
            timeout: Duration::from_secs(5),
        };
        let mut team = self.decode_team(team_id).await;
        let body = format!(
            r#"{{"team_id":"{team_id}","member":{{"role":"user","user_id":"{user_id}"}}}}"#
        );
        let request: TeamMemberAddRequest = serde_json::from_str(&body).unwrap();
        session
            .add(&request, &mut team, &proxy_admin())
            .await
            .unwrap()
    }

    async fn roster_roles(&self, team_id: &str) -> Vec<String> {
        let JsonData::Array(entries) = self.json(SELECT_ROSTER, &[&team_id]).await else {
            panic!("the roster is not an array");
        };
        entries
            .iter()
            .filter_map(|entry| {
                let JsonData::Object(fields) = entry else {
                    return None;
                };
                match fields.get("role")? {
                    JsonData::String(role) => Some(role.clone()),
                    JsonData::Null
                    | JsonData::Bool(_)
                    | JsonData::Number(_)
                    | JsonData::Array(_)
                    | JsonData::Object(_) => None,
                }
            })
            .collect()
    }

    async fn roster_ids(&self, team_id: &str) -> Vec<String> {
        let JsonData::Array(entries) = self.json(SELECT_ROSTER, &[&team_id]).await else {
            panic!("the roster is not an array");
        };
        entries
            .iter()
            .filter_map(|entry| {
                let JsonData::Object(fields) = entry else {
                    return None;
                };
                match fields.get("user_id")? {
                    JsonData::String(user_id) => Some(user_id.clone()),
                    JsonData::Null
                    | JsonData::Bool(_)
                    | JsonData::Number(_)
                    | JsonData::Array(_)
                    | JsonData::Object(_) => None,
                }
            })
            .collect()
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

struct FailingBudget;

#[async_trait]
impl MemberBudgetWrite for FailingBudget {
    async fn upsert(
        &self,
        _session: &DbSession<'_>,
        _request: &MemberBudgetUpsert<'_>,
    ) -> Result<(), MemberWriteError> {
        Err(MemberWriteError::Internal {
            message: String::from("injected budget failure"),
        })
    }
}

pub(crate) async fn pinned_rows() {
    let harness = Harness::open().await;
    harness.seed_team("t1", "[]").await;
    let decoded = harness.decode_team("t1").await;
    assert!(decoded.fields.base.admins.is_empty());
    assert!(decoded.fields.base.members.is_empty());
    let addition = harness.add_member("t1", "u2").await;
    assert_eq!(harness.roster_ids("t1").await, vec![String::from("u2")]);
    assert_eq!(addition.updated_team_memberships.len(), 1);
    assert!(harness.flag(SELECT_MEMBERSHIP, &[&"t1", &"u2"]).await);
    assert!(harness.flag(SELECT_USER, &[&"u2"]).await);
    harness.close().await;
}

pub(crate) async fn failure_effects() {
    let harness = Harness::open().await;
    harness.seed_team("t1", ROSTER_U1).await;
    harness.seed_user("u1", Some("u1@example.com")).await;
    let provided = BTreeMap::new();
    let plan = MemberUpdatePlan {
        team_id: "t1",
        user_id: "u1",
        user_email: None,
        role: Some(MemberRole::Admin),
        existing_budget_id: None,
        team_default_budget_id: None,
        provided: &provided,
        actor: "admin",
    };
    let session = PostgresMemberUpdate {
        store: &harness.store,
        timeout: Duration::from_secs(5),
    };
    let error = session.update(&plan, &FailingBudget).await.unwrap_err();
    assert_eq!(error.status(), 500);
    assert_eq!(harness.roster_roles("t1").await, vec![String::from("user")]);
    harness.close().await;
}
