use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock};
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::SecretString;
use tokio_postgres::NoTls;
use tokio_postgres::types::ToSql;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use crate::auth_errors::conversion::AuthFailure;
use crate::auth_key_lookup::jwt::DatabaseJwtMappings;
use crate::master_database_auth::ports::MasterKeyResolver;
use crate::resolved_key::auth::UserAPIKeyAuth;

use super::super::ports::{KeyCreator, MappingWrite, MappingWriteError, NewKey, NewMapping};

pub(super) const SCHEMA: &str = r#"
CREATE TABLE "LiteLLM_JWTKeyMapping" (
    id text PRIMARY KEY,
    token text NOT NULL,
    jwt_issuer text NOT NULL,
    jwt_claim_name text NOT NULL,
    jwt_claim_value text NOT NULL,
    description text,
    is_active boolean NOT NULL,
    created_by text,
    updated_by text,
    UNIQUE (jwt_issuer, jwt_claim_name, jwt_claim_value)
);
CREATE TABLE "LiteLLM_VerificationToken" (
    token text PRIMARY KEY,
    user_id text,
    team_id text,
    org_id text,
    end_user_id text
);
"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(super) struct Pg {
    fixture: PostgresFixture,
    pub(super) pool: Pool,
    tasks: TaskTracker,
}

impl Pg {
    pub(super) async fn start(statements: Vec<String>) -> Self {
        let configured = Environment::parse_from(["jwt-key-resolution-tests"])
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
        Self {
            fixture,
            pool,
            tasks: TaskTracker::new(),
        }
    }

    pub(super) fn source(&self) -> DatabaseJwtMappings {
        DatabaseJwtMappings {
            stores: RoutedStores::writer_only(Arc::new(PostgresStore {
                pool: Some(self.pool.clone()),
            })),
            default_deadline_seconds: 5.0,
            tracker: Arc::new(DbLookupStallTracker {
                clock: SystemClock,
                last_hit: Mutex::new(None),
            }),
            tasks: self.tasks.clone(),
        }
    }

    pub(super) async fn execute(&self, sql: &str) {
        let client = self.pool.get().await.unwrap();
        client.batch_execute(sql).await.unwrap();
    }

    pub(super) async fn count(&self, sql: &str) -> i64 {
        let client = self.pool.get().await.unwrap();
        let row = client.query_one(sql, &[]).await.unwrap();
        row.get(0)
    }

    pub(super) async fn mapping_rows(&self) -> Vec<(String, String, String, String, bool)> {
        let client = self.pool.get().await.unwrap();
        let rows = client
            .query(
                r#"SELECT token, jwt_issuer, jwt_claim_name, jwt_claim_value, is_active
                   FROM "LiteLLM_JWTKeyMapping" ORDER BY id"#,
                &[],
            )
            .await
            .unwrap();
        let mut found = Vec::with_capacity(rows.len());
        for row in rows {
            found.push((row.get(0), row.get(1), row.get(2), row.get(3), row.get(4)));
        }
        found
    }

    pub(super) async fn close(self) {
        self.tasks.close();
        self.tasks.wait().await;
        self.pool.close();
        self.fixture.close_async().await.unwrap();
    }
}

// the key row B893's helper would persist before the mapping: a hashed verification token
pub(super) struct PgKeyCreator {
    pub(super) pool: Pool,
    pub(super) plaintext: String,
}

#[async_trait]
impl KeyCreator for PgKeyCreator {
    async fn create(&self, request: NewKey<'_>) -> Result<SecretString, AuthFailure> {
        let client = self.pool.get().await.map_err(|error| AuthFailure::Other {
            message: error.to_string(),
            param: None,
        })?;
        client
            .execute(
                r#"INSERT INTO "LiteLLM_VerificationToken" (token, user_id, team_id, org_id)
                   VALUES ($1, $2, $3, $4)"#,
                &[
                    &hash_token(&self.plaintext),
                    &request.user_id,
                    &request.team_id,
                    &request.organization_id,
                ],
            )
            .await
            .map_err(|error| AuthFailure::Other {
                message: error.to_string(),
                param: None,
            })?;
        Ok(SecretString::from(self.plaintext.clone()))
    }
}

// the mapping insert and the orphan cleanup, with the database's own unique violation left as text
pub(super) struct PgMappingWrite {
    pub(super) pool: Pool,
}

impl PgMappingWrite {
    async fn execute(
        &self,
        statement: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<(), MappingWriteError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|error| MappingWriteError::message(error.to_string()))?;
        client
            .execute(statement, params)
            .await
            .map(|_count| ())
            .map_err(|error| database_failure(&error))
    }
}

// tokio-postgres prints only "db error"; the server's own message is the text the race classification reads
fn database_failure(error: &tokio_postgres::Error) -> MappingWriteError {
    let message = error.as_db_error().map_or_else(
        || error.to_string(),
        |database| database.message().to_owned(),
    );
    MappingWriteError::message(message)
}

#[async_trait]
impl MappingWrite for PgMappingWrite {
    async fn create(&self, mapping: NewMapping<'_>) -> Result<(), MappingWriteError> {
        self.execute(
            r#"INSERT INTO "LiteLLM_JWTKeyMapping"
               (id, token, jwt_issuer, jwt_claim_name, jwt_claim_value, is_active, created_by, updated_by)
               VALUES ($1, $2, $3, $4, $5, true, $6, $7)"#,
            &[
                &Uuid::new_v4().to_string(),
                &mapping.token,
                &mapping.jwt_issuer,
                &mapping.jwt_claim_name,
                &mapping.jwt_claim_value,
                &mapping.created_by,
                &mapping.updated_by,
            ],
        )
        .await
    }

    async fn delete_key(&self, token_hash: &str) -> Result<(), MappingWriteError> {
        self.execute(
            r#"DELETE FROM "LiteLLM_VerificationToken" WHERE token = $1"#,
            &[&token_hash],
        )
        .await
    }
}

// an identity that hands back the row the pinned verification-token fixture describes
pub(super) struct PgIdentity {
    pub(super) key: UserAPIKeyAuth,
}

#[async_trait]
impl MasterKeyResolver for PgIdentity {
    async fn resolve(&self, _hashed_token: &str) -> Result<UserAPIKeyAuth, AuthFailure> {
        Ok(self.key.clone())
    }
}

pub(super) fn hash_of(plaintext: &str) -> String {
    hash_token(plaintext)
}
