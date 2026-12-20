use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::sql::BASELINE;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::types::{FromSql, ToSql};
use tokio_postgres::{Config, NoTls};

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(crate) struct Harness {
    fixture: PostgresFixture,
    pool: Pool,
    pub(crate) store: PostgresStore,
}

impl Harness {
    pub(crate) async fn open() -> Self {
        let url = Environment::parse_from(["scim-access-reconciliation-tests"])
            .url
            .filter(|url| !url.is_empty())
            .map(SecretString::from);
        let mut task =
            PostgresFixture::provision_with_statements(url.as_ref(), vec![BASELINE.to_owned()]);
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

    pub(crate) async fn exec(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) {
        let client = self.pool.get().await.expect("a pooled client");
        client
            .execute(sql, params)
            .await
            .expect("the fixture write");
    }

    pub(crate) async fn batch(&self, sql: &str) {
        let client = self.pool.get().await.expect("a pooled client");
        client.batch_execute(sql).await.expect("the fixture batch");
    }

    pub(crate) async fn one<T>(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> T
    where
        T: for<'row> FromSql<'row>,
    {
        let client = self.pool.get().await.expect("a pooled client");
        client
            .query_one(sql, params)
            .await
            .expect("the fixture read")
            .get(0)
    }

    pub(crate) async fn close(self) {
        self.pool.close();
        self.fixture
            .close_async()
            .await
            .expect("the fixture closes");
    }
}
