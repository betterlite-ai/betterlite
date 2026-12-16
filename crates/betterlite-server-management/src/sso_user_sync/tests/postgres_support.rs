#![cfg(test)]

use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::key_user_writes::retry::{
    FailureEvent, FailureFuture, FailureSink, SystemWriteClock,
};
use betterlite_db::key_user_writes::{KeyUserWriteError, KeyUserWrites, WritePorts};
use betterlite_db::migration_ledger::lock::JitterSource;
use betterlite_db::tool_spend::TokioPause;
use betterlite_db::user_repository::projection::decode_user_record;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use clap::Parser;
use deadpool_postgres::{Client, Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::{Config, NoTls};

use crate::sso_user_sync::identity::SsoUserUpdateData;
use crate::sso_user_sync::writes::SsoUserWrites as _;

const INSERT_USER: &str = r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "user_email", "user_alias", "user_role", "models", "teams") VALUES ($1, $2, $3, $4, $5, $6)"#;
const SELECT_USER: &str =
    r#"SELECT row_to_json(u)::text FROM "LiteLLM_UserTable" u WHERE u."user_id" = $1"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(super) struct Seed<'seed> {
    pub user_id: &'seed str,
    pub email: &'seed str,
    pub alias: &'seed str,
    pub role: &'seed str,
    pub models: &'seed [String],
    pub teams: &'seed [String],
}

pub(super) struct Harness {
    fixture: PostgresFixture,
    pool: Pool,
}

impl Harness {
    pub(super) async fn open() -> Self {
        let url = Environment::parse_from(["sso-user-sync-tests"])
            .url
            .map(SecretString::from);
        let statements = pinned_schema::statements()
            .await
            .expect("the pinned schema statements");
        let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
            .resolve()
            .await
            .expect("a provisioned database");
        let config: Config = fixture
            .options
            .url
            .expose_secret()
            .parse()
            .expect("the database url");
        let pool = Pool::builder(Manager::new(config, NoTls))
            .build()
            .expect("the connection pool");
        Self { fixture, pool }
    }

    pub(super) async fn client(&self) -> Client {
        self.pool.get().await.expect("a pooled connection")
    }

    pub(super) async fn seed_user(&self, seed: &Seed<'_>) {
        let client = self.client().await;
        client
            .execute(
                INSERT_USER,
                &[
                    &seed.user_id,
                    &seed.email,
                    &seed.alias,
                    &seed.role,
                    &seed.models,
                    &seed.teams,
                ],
            )
            .await
            .expect("the seeded user");
    }

    pub(super) async fn user(&self, user_id: &str) -> Option<LiteLLMUserTable> {
        let client = self.client().await;
        let text: Option<String> = client
            .query_opt(SELECT_USER, &[&user_id])
            .await
            .expect("the row")
            .map(|row| row.get(0));
        decode_user_record(text?.as_bytes()).expect("a decodable user row")
    }

    pub(super) async fn close(self) {
        self.pool.close();
        self.fixture
            .close_async()
            .await
            .expect("the database drops");
    }
}

struct NoJitter;

impl JitterSource for NoJitter {
    fn uniform_nanos(&self, _upper_exclusive_nanos: u64) -> u64 {
        0
    }
}

struct NoSink;

impl FailureSink for NoSink {
    fn record(&self, _event: FailureEvent<'_>) -> FailureFuture<'_> {
        Box::pin(async {})
    }
}

pub(super) async fn write_update(
    client: &Client,
    user_id: &str,
    data: &SsoUserUpdateData,
) -> Result<(), KeyUserWriteError> {
    let jitter = NoJitter;
    let sink = NoSink;
    let writes = KeyUserWrites {
        client,
        ports: WritePorts {
            clock: &SystemWriteClock,
            jitter: &jitter,
            pause: &TokioPause,
            sink: &sink,
        },
    };
    writes.write_update(user_id, data).await
}
