use async_trait::async_trait;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::SecretString;
use tokio_postgres::NoTls;

use crate::jwt_provisioning::error::ProvisioningError;
use crate::jwt_provisioning::fixtures::writes::proxy_exception;
use crate::jwt_provisioning::fixtures::{Log, log};
use crate::jwt_provisioning::ports::ProvisioningWrites;
use crate::resolved_key::auth::UserAPIKeyAuth;

// The two tables these tests pin: the role column and the roster rows, with one team the database refuses.
const SCHEMA: &str = r#"
CREATE TABLE "LiteLLM_UserTable" (
    user_id text PRIMARY KEY,
    user_role text
);
CREATE TABLE "LiteLLM_TeamMembership" (
    user_id text NOT NULL,
    team_id text NOT NULL CHECK (team_id <> 'broken-team'),
    PRIMARY KEY (user_id, team_id)
);
"#;

// Rows a second initialization wrote, including one user the run must not touch.
const SEED: &str = r#"
INSERT INTO "LiteLLM_UserTable" (user_id, user_role) VALUES ('user-1', NULL), ('user-2', 'internal_user');
INSERT INTO "LiteLLM_TeamMembership" (user_id, team_id) VALUES ('user-1', 'old-team'), ('user-2', 'old-team');
"#;

#[must_use]
pub(super) fn pinned_schema() -> String {
    SCHEMA.to_owned()
}

#[must_use]
pub(super) fn pinned_seed() -> String {
    SEED.to_owned()
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(super) struct Pg {
    fixture: PostgresFixture,
    pub(super) pool: Pool,
}

impl Pg {
    pub(super) async fn start(statements: Vec<String>) -> Self {
        let configured = Environment::parse_from(["jwt-provisioning-tests"])
            .url
            .map(SecretString::from);
        let fixture = PostgresFixture::provision_with_statements(configured.as_ref(), statements)
            .resolve()
            .await
            .unwrap();
        let pool = Pool::builder(Manager::new(fixture.options.config.clone(), NoTls))
            .max_size(2)
            .build()
            .unwrap();
        Self { fixture, pool }
    }

    pub(super) async fn user_role(&self, user_id: &str) -> Option<String> {
        let client = self.pool.get().await.unwrap();
        let row = client
            .query_opt(
                r#"SELECT user_role FROM "LiteLLM_UserTable" WHERE user_id = $1"#,
                &[&user_id],
            )
            .await
            .unwrap()?;
        row.get(0)
    }

    pub(super) async fn teams_of(&self, user_id: &str) -> Vec<String> {
        let client = self.pool.get().await.unwrap();
        let rows = client
            .query(
                r#"SELECT team_id FROM "LiteLLM_TeamMembership" WHERE user_id = $1 ORDER BY team_id"#,
                &[&user_id],
            )
            .await
            .unwrap();
        rows.into_iter().map(|row| row.get(0)).collect()
    }

    pub(super) async fn close(self) {
        self.pool.close();
        self.fixture.close_async().await.unwrap();
    }
}

// The server adapter's row writes over the pinned tables: one role column and the roster rows.
pub(super) struct PgWrites {
    pool: Pool,
    pub(super) log: Log,
}

impl PgWrites {
    pub(super) fn new(pool: Pool) -> Self {
        Self { pool, log: log() }
    }

    async fn insert(&self, user_id: &str, team_id: &str) -> Result<(), ProvisioningError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|error| database_error(error.to_string()))?;
        client
            .execute(
                r#"INSERT INTO "LiteLLM_TeamMembership" (user_id, team_id) VALUES ($1, $2)"#,
                &[&user_id, &team_id],
            )
            .await
            .map(|_inserted| ())
            .map_err(|error| database_error(db_message(&error)))
    }

    async fn delete(&self, user_id: &str, team_id: &str) -> Result<(), ProvisioningError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|error| database_error(error.to_string()))?;
        client
            .execute(
                r#"DELETE FROM "LiteLLM_TeamMembership" WHERE user_id = $1 AND team_id = $2"#,
                &[&user_id, &team_id],
            )
            .await
            .map(|_removed| ())
            .map_err(|error| database_error(db_message(&error)))
    }
}

#[async_trait]
impl ProvisioningWrites for PgWrites {
    async fn update_user_role(&self, user_id: &str, role: &str) -> Result<(), ProvisioningError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|error| database_error(error.to_string()))?;
        let updated = client
            .execute(
                r#"UPDATE "LiteLLM_UserTable" SET user_role = $2 WHERE user_id = $1"#,
                &[&user_id, &role],
            )
            .await
            .map_err(|error| database_error(db_message(&error)))?;
        if updated == 0 {
            return Err(database_error(format!("no user row for {user_id}")));
        }
        Ok(())
    }

    async fn add_team_member(
        &self,
        user_id: &str,
        team: &LiteLLMTeamTable,
        _principal: &UserAPIKeyAuth,
    ) -> Result<(), ProvisioningError> {
        self.insert(user_id, &team.fields.base.team_id).await
    }

    // raise_on_error=False: every add and remove is attempted, and a failed write is logged, not raised.
    async fn patch_team_membership(
        &self,
        user_id: &str,
        teams_to_add: &[String],
        teams_to_remove: &[String],
    ) {
        for team_id in teams_to_add {
            if let Err(error) = self.insert(user_id, team_id).await {
                self.log
                    .lock()
                    .unwrap()
                    .push(format!("roster failed {user_id} {team_id}: {error}"));
            }
        }
        for team_id in teams_to_remove {
            if let Err(error) = self.delete(user_id, team_id).await {
                self.log
                    .lock()
                    .unwrap()
                    .push(format!("roster failed {user_id} {team_id}: {error}"));
            }
        }
    }
}

fn database_error(message: String) -> ProvisioningError {
    let mut exception = proxy_exception("internal_server_error", 500);
    exception.message = message;
    ProvisioningError::Proxy(Box::new(exception))
}

// tokio-postgres prints only "db error"; the server's own message names the constraint.
fn db_message(error: &tokio_postgres::Error) -> String {
    error.as_db_error().map_or_else(
        || error.to_string(),
        |database| database.message().to_owned(),
    )
}
