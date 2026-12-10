use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::auth_user_lookup::ports::DefaultTeamEnrollment as _;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::member_row_write::Settings;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::{DbSession, PostgresStore};
use betterlite_db::team_rows::member::{Member, MemberRole};
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use betterlite_server_base::key_fields::values::Amount;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::types::ToSql;
use tokio_postgres::{Config, NoTls};

use crate::default_user_teams::enrollment::ConfiguredDefaultTeams;
use crate::default_user_teams::tests::support;
use crate::member_request_contracts::members::TeamMemberAddRequest;
use crate::member_row_write::error::MemberRowWriteError;
use crate::member_row_write::ports::{MemberBudgetRequest, MemberBudgetSelection};
use crate::team_member_add_service::MEMBER_ADD_TX_TIMEOUT;
use crate::team_member_writes::ports::{MemberAddSession as _, MemberUpdateSession as _};
use crate::team_member_writes::postgres::{PostgresMemberAdd, PostgresMemberUpdate};
use crate::user_fields::membership::{TeamAddCall, TeamAddError, TeamMemberAdder};

const INSERT_TEAM: &str = r#"INSERT INTO "LiteLLM_TeamTable" ("team_id", "members_with_roles") VALUES ($1, $2::text::jsonb)"#;
const SELECT_ROSTER: &str =
    r#"SELECT "members_with_roles"::TEXT FROM "LiteLLM_TeamTable" WHERE "team_id" = $1"#;
const SELECT_MEMBERSHIP: &str = r#"SELECT EXISTS (SELECT 1 FROM "LiteLLM_TeamMembership" WHERE "team_id" = $1 AND "user_id" = $2)"#;
// a supplied user_id creates the row without the member's email, the way LiteLLM's upsert does
const SELECT_USER: &str = r#"SELECT EXISTS (SELECT 1 FROM "LiteLLM_UserTable" WHERE "user_id" = $1 AND "user_email" IS NULL)"#;

#[derive(Parser)]
struct PostgresEnvironment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct Harness {
    fixture: PostgresFixture,
    pool: Pool,
    store: PostgresStore,
}

impl Harness {
    async fn open() -> Self {
        let url = PostgresEnvironment::parse_from(["default-user-teams-tests"])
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

    async fn flag(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> bool {
        let client = self.pool.get().await.expect("a pooled connection");
        client.query_one(sql, params).await.expect("the row").get(0)
    }

    async fn roster(&self, team_id: &str) -> Vec<Member> {
        let client = self.pool.get().await.expect("a pooled connection");
        let text: String = client
            .query_one(SELECT_ROSTER, &[&team_id])
            .await
            .expect("the roster row")
            .get(0);
        serde_json::from_str(&text).expect("the stored roster")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RecordedBudget {
    max_budget_in_team: Option<Amount>,
    has_session: bool,
}

#[derive(Default)]
struct RecordingBudget {
    calls: Mutex<Vec<RecordedBudget>>,
}

#[async_trait]
impl MemberBudgetSelection for RecordingBudget {
    async fn resolve<'call>(
        &self,
        request: &'call MemberBudgetRequest<'call>,
        session: Option<&'call DbSession<'call>>,
    ) -> Result<Option<String>, MemberRowWriteError> {
        self.calls.lock().unwrap().push(RecordedBudget {
            max_budget_in_team: request.max_budget_in_team,
            has_session: session.is_some(),
        });
        Ok(None)
    }
}

// B790's adder over the real B808 service and Postgres: find the team, then run the locked membership add
struct ServiceAdder {
    store: PostgresStore,
    availability: Availability,
    settings: Settings,
    budget: Arc<RecordingBudget>,
}

#[async_trait]
impl TeamMemberAdder for ServiceAdder {
    async fn add_member(&self, call: &TeamAddCall<'_>) -> Result<(), TeamAddError> {
        let lookup = PostgresMemberUpdate {
            store: &self.store,
            timeout: MEMBER_ADD_TX_TIMEOUT,
        };
        let Some(mut team) = lookup
            .find_team(&call.request.team_id)
            .await
            .map_err(|error| TeamAddError::Other {
                message: error.to_string(),
            })?
        else {
            return Err(TeamAddError::Http {
                status: 404,
                message: "team not found".to_owned(),
            });
        };
        let client = PrismaClient {
            writer: &self.store,
            reader: &self.store,
            availability: &self.availability,
        };
        let session = PostgresMemberAdd {
            client,
            settings: &self.settings,
            params: None,
            budget: self.budget.as_ref(),
            timeout: MEMBER_ADD_TX_TIMEOUT,
        };
        let _addition = session
            .add(call.request, &mut team, call.caller)
            .await
            .map_err(|error| TeamAddError::Other {
                message: error.to_string(),
            })?;
        Ok(())
    }
}

// one default team persists through the real membership service while the missing one only fails its own call
#[tokio::test]
async fn enrollment_persists_through_the_membership_service() {
    let harness = Harness::open().await;
    let seeded = "[]".to_owned();
    harness.exec(INSERT_TEAM, &[&"team-ok", &seeded]).await;
    let settings = support::load(
        "litellm_settings:\n  default_internal_user_params:\n    teams:\n      - team_id: team-ok\n        user_role: admin\n        max_budget_in_team: 0\n      - team-missing\n",
    );
    let budget = Arc::new(RecordingBudget::default());
    let adder = Arc::new(ServiceAdder {
        store: harness.store.clone(),
        availability: Availability::default(),
        settings: Settings::default(),
        budget: budget.clone(),
    });
    let port = ConfiguredDefaultTeams::new(settings, adder);
    let auth: UserAPIKeyAuth =
        support::auth(&[("user_id", "enroll-admin"), ("user_role", "proxy_admin")]);
    port.enroll("user-1", Some("user-1@example.com"), &auth)
        .await
        .expect("the partial enrollment reports no failure");
    assert!(
        harness
            .flag(SELECT_MEMBERSHIP, &[&"team-ok", &"user-1"])
            .await
    );
    assert!(harness.flag(SELECT_USER, &[&"user-1"]).await);
    let roster = harness.roster("team-ok").await;
    assert_eq!(roster.len(), 1);
    assert_eq!(roster[0].base.user_id.as_deref(), Some("user-1"));
    assert_eq!(
        roster[0].base.user_email.as_deref(),
        Some("user-1@example.com")
    );
    assert_eq!(roster[0].role, MemberRole::Admin);
    let calls = budget.calls.lock().unwrap().clone();
    assert_eq!(
        calls,
        vec![RecordedBudget {
            max_budget_in_team: Some(Amount(Decimal::ZERO)),
            has_session: true,
        }]
    );
    harness.close().await;
}
