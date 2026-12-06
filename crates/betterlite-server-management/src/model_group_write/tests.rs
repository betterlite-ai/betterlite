#![cfg(test)]

mod create;
mod database;
mod delete;
mod exceptions;
mod reload;
mod support;
mod update;

use std::collections::BTreeSet;
use std::sync::atomic::AtomicUsize;

use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

use crate::model_group_data::ports::{BudgetInclude, GroupDatabase as _};
use crate::model_group_data::store::PostgresGroupData;
use crate::model_group_data::types::DeploymentRow;

use self::database::RecordingDatabase;
use self::support::{Failures, Operations};

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn postgres_pool() -> (PostgresFixture, Pool) {
    let url = Environment::parse_from(["model-group-write-postgres-tests"])
        .url
        .map(SecretString::from);
    let statements = catalog_statements(&PACKAGED_CATALOGS).expect("the migration text");
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .expect("the database fixture");
    let pool = Pool::builder(Manager::new(
        fixture
            .options
            .url
            .expose_secret()
            .parse()
            .expect("the database url"),
        NoTls,
    ))
    .max_size(1)
    .build()
    .expect("the database pool");
    (fixture, pool)
}

// One provisioned Postgres database, the operation log every handler step writes to, and the failure queues the exception cases inject.
pub(crate) struct Fixture {
    postgres: PostgresFixture,
    pool: Pool,
    store: PostgresStore,
    availability: Availability,
    operations: Operations,
    hidden: BTreeSet<String>,
    reads: AtomicUsize,
    all_read_failures: Failures,
    write_failures: Failures,
    budget_delete_failures: Failures,
}

impl Fixture {
    pub(crate) async fn new() -> Self {
        let (fixture, pool) = postgres_pool().await;
        let store = PostgresStore {
            pool: Some(pool.clone()),
        };
        Self {
            postgres: fixture,
            pool,
            store,
            availability: Availability::default(),
            operations: Operations::default(),
            hidden: BTreeSet::new(),
            reads: AtomicUsize::new(0),
            all_read_failures: Failures::default(),
            write_failures: Failures::default(),
            budget_delete_failures: Failures::default(),
        }
    }

    pub(crate) async fn seeded(seed: &str) -> Self {
        let fixture = Self::new().await;
        fixture.execute(seed).await;
        fixture
    }

    // The row the first all-deployments read leaves out, so the existence pass runs as LiteLLM's does when that row is not yet in the map.
    pub(crate) fn hide(&mut self, model_id: &str) {
        self.hidden.insert(model_id.to_owned());
    }

    pub(crate) fn fail_next_all_read(&self, message: &str) {
        self.all_read_failures.push(message);
    }

    pub(crate) fn fail_next_write(&self, message: &str) {
        self.write_failures.push(message);
    }

    pub(crate) fn fail_next_budget_delete(&self, message: &str) {
        self.budget_delete_failures.push(message);
    }

    pub(crate) fn database(&self) -> RecordingDatabase<'_> {
        RecordingDatabase {
            inner: PostgresGroupData {
                client: Some(PrismaClient {
                    writer: &self.store,
                    reader: &self.store,
                    availability: &self.availability,
                }),
            },
            operations: self.operations.clone(),
            hidden: &self.hidden,
            reads: &self.reads,
            all_read_failures: &self.all_read_failures,
            write_failures: &self.write_failures,
            budget_delete_failures: &self.budget_delete_failures,
        }
    }

    pub(crate) fn operations(&self) -> Operations {
        self.operations.clone()
    }

    pub(crate) async fn execute(&self, sql: &str) {
        let client = self.pool.get().await.expect("the database connection");
        client.batch_execute(sql).await.expect("the seeded rows");
    }

    pub(crate) async fn rows(&self) -> Vec<DeploymentRow> {
        let database = self.plain_database();
        let mut rows = database
            .deployment_find_many(None)
            .await
            .expect("the deployment rows");
        rows.sort_by(|left, right| left.model_id.cmp(&right.model_id));
        rows
    }

    pub(crate) async fn budget_groups(&self) -> Vec<String> {
        let database = self.plain_database();
        database
            .budget_find_many(BudgetInclude {
                litellm_budget_table: false,
            })
            .await
            .expect("the budget rows")
            .into_iter()
            .map(|row| row.access_group_name)
            .collect()
    }

    pub(crate) async fn column(&self, sql: &str) -> Vec<String> {
        let client = self.pool.get().await.expect("the database connection");
        let rows = client.query(sql, &[]).await.expect("the selected rows");
        rows.iter().map(|row| row.get(0)).collect()
    }

    pub(crate) async fn teardown(self) {
        self.pool.close();
        self.postgres
            .close_async()
            .await
            .expect("the fixture teardown");
    }

    fn plain_database(&self) -> PostgresGroupData<'_> {
        PostgresGroupData {
            client: Some(PrismaClient {
                writer: &self.store,
                reader: &self.store,
                availability: &self.availability,
            }),
        }
    }
}
