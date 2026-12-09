use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::PydanticBool;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::sql::BASELINE;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::{Config, NoTls};

use super::super::ports::KeyBlockStore as _;
use super::super::postgres::PostgresKeyBlock;
use super::support::now;

// The Prisma schema carries settings_updated_at; the trimmed baseline schema predates it
const SETTINGS_UPDATED_AT_COLUMN: &str = "ALTER TABLE \"LiteLLM_VerificationToken\" ADD COLUMN IF NOT EXISTS \"settings_updated_at\" TIMESTAMP(3)";
// The same for the policies list Prisma keeps on the row
const POLICIES_COLUMN: &str = "ALTER TABLE \"LiteLLM_VerificationToken\" ADD COLUMN IF NOT EXISTS \"policies\" TEXT[] DEFAULT ARRAY[]::TEXT[]";

#[derive(Parser)]
struct Environment {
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
        let url = Environment::parse_from(["key-block-tests"])
            .url
            .filter(|url| !url.is_empty())
            .map(SecretString::from);
        let mut task = PostgresFixture::provision_with_statements(
            url.as_ref(),
            vec![
                BASELINE.to_owned(),
                SETTINGS_UPDATED_AT_COLUMN.to_owned(),
                POLICIES_COLUMN.to_owned(),
            ],
        );
        let fixture = task.resolve().await.expect("a Postgres fixture");
        let config: Config = fixture
            .options
            .url
            .expose_secret()
            .parse()
            .expect("the fixture url");
        let pool = Pool::builder(Manager::new(config, NoTls))
            .build()
            .expect("a connection pool");
        let store = PostgresStore {
            pool: Some(pool.clone()),
        };
        Self {
            fixture,
            pool,
            store,
        }
    }

    async fn insert_key(&self, token: &str) {
        let client = self.pool.get().await.expect("a pooled client");
        client
            // a Prisma create leaves the required list fields as [], never NULL
            .execute(
                "INSERT INTO \"LiteLLM_VerificationToken\" (\"token\", \"models\") VALUES ($1, ARRAY[]::TEXT[])",
                &[&token],
            )
            .await
            .expect("the fixture write");
    }

    async fn insert_key_with_policies(&self, token: &str, policies: &[&str]) {
        let stored: Vec<String> = policies.iter().map(|policy| (*policy).to_owned()).collect();
        let client = self.pool.get().await.expect("a pooled client");
        client
            .execute(
                "INSERT INTO \"LiteLLM_VerificationToken\" (\"token\", \"models\", \"policies\") VALUES ($1, ARRAY[]::TEXT[], $2)",
                &[&token, &stored],
            )
            .await
            .expect("the fixture write");
    }

    async fn blocked(&self, token: &str) -> bool {
        let client = self.pool.get().await.expect("a pooled client");
        client
            .query_one(
                "SELECT COALESCE(\"blocked\", FALSE) FROM \"LiteLLM_VerificationToken\" WHERE \"token\" = $1",
                &[&token],
            )
            .await
            .expect("the fixture read")
            .get(0)
    }

    async fn settings_stamp(&self, token: &str) -> Option<String> {
        let client = self.pool.get().await.expect("a pooled client");
        let row = client
            .query_opt(
                "SELECT \"settings_updated_at\"::text FROM \"LiteLLM_VerificationToken\" WHERE \"token\" = $1",
                &[&token],
            )
            .await
            .expect("the fixture read");
        row.map(|stored| stored.get(0))
    }

    async fn close(self) {
        self.pool.close();
        self.fixture
            .close_async()
            .await
            .expect("the fixture closes");
    }
}

#[tokio::test]
async fn postgres_find_and_update_round_trip() {
    let harness = Harness::open().await;
    harness.insert_key("hash-round-trip").await;
    let table = PostgresKeyBlock {
        store: &harness.store,
    };
    let found = table.find("hash-round-trip").await.expect("the row reads");
    let row = found.expect("the row exists");
    assert_eq!(
        row.token
            .as_ref()
            .map(|token| token.expose_secret().to_owned()),
        Some(String::from("hash-round-trip"))
    );
    let updated = table
        .update_blocked("hash-round-trip", true, now())
        .await
        .expect("the row writes");
    let written = updated.expect("the update returns the row");
    assert_eq!(written.token.blocked, Some(PydanticBool(true)));
    assert!(written.policies.is_empty());
    assert!(harness.blocked("hash-round-trip").await);
    assert!(harness.settings_stamp("hash-round-trip").await.is_some());
    let unblocked = table
        .update_blocked("hash-round-trip", false, now())
        .await
        .expect("the row writes again");
    assert_eq!(
        unblocked.expect("the update returns the row").token.blocked,
        Some(PydanticBool(false))
    );
    assert!(!harness.blocked("hash-round-trip").await);
    harness.close().await;
}

#[tokio::test]
async fn postgres_update_reads_the_policies_column() {
    let harness = Harness::open().await;
    harness
        .insert_key_with_policies("hash-policies", &["policy-one", "policy-two"])
        .await;
    let table = PostgresKeyBlock {
        store: &harness.store,
    };
    let updated = table
        .update_blocked("hash-policies", true, now())
        .await
        .expect("the row writes");
    let written = updated.expect("the update returns the row");
    assert_eq!(
        written.policies,
        vec![
            JsonData::String(String::from("policy-one")),
            JsonData::String(String::from("policy-two")),
        ]
    );
    assert_eq!(written.token.blocked, Some(PydanticBool(true)));
    harness.close().await;
}

#[tokio::test]
async fn postgres_update_missing_row_is_null() {
    let harness = Harness::open().await;
    let table = PostgresKeyBlock {
        store: &harness.store,
    };
    let updated = table
        .update_blocked("hash-absent", true, now())
        .await
        .expect("a missing row is not an error");
    assert!(updated.is_none());
    harness.close().await;
}

#[tokio::test]
async fn postgres_find_missing_is_none() {
    let harness = Harness::open().await;
    let table = PostgresKeyBlock {
        store: &harness.store,
    };
    assert!(
        table
            .find("hash-absent")
            .await
            .expect("the read succeeds")
            .is_none()
    );
    harness.close().await;
}
