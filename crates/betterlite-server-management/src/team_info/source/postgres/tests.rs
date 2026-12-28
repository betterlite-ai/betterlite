#![cfg(test)]

use std::sync::Arc;
use std::sync::atomic::Ordering;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::migration_ledger::lock::JitterSource as _;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

use super::{NoJitter, PostgresTeamInfoStore};
use crate::team_info::source::TeamInfoStore as _;

const TEAM_SEED: &str =
    r#"INSERT INTO "LiteLLM_TeamTable" (team_id, team_alias) VALUES ('t1', $1)"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

#[test]
fn no_jitter_draws_zero_nanos() {
    assert_eq!(NoJitter.uniform_nanos(10), 0);
}

// one database per side, its team row named after the side that holds it
async fn side(alias: &str) -> (PostgresFixture, Arc<PostgresStore>) {
    let url = Environment::parse_from(["team-info-replica-tests"])
        .url
        .map(SecretString::from);
    let statements = catalog_statements(&PACKAGED_CATALOGS).unwrap();
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .unwrap();
    let manager = Manager::new(fixture.options.url.expose_secret().parse().unwrap(), NoTls);
    let pool = Pool::builder(manager).max_size(2).build().unwrap();
    pool.get()
        .await
        .unwrap()
        .execute(TEAM_SEED, &[&alias])
        .await
        .unwrap();
    (fixture, Arc::new(PostgresStore { pool: Some(pool) }))
}

async fn team_alias(store: &PostgresTeamInfoStore<'_>) -> Option<JsonData> {
    let Some(JsonData::Object(fields)) = store.team("t1").await.unwrap() else {
        panic!("the team row reads as an object");
    };
    fields.get("team_alias").cloned()
}

// LiteLLM's team_info reads TeamRepository(prisma_client), so the replica answers until a probe marks it down
#[tokio::test]
async fn team_info_reads_the_replica() {
    let (writer_database, writer) = side("writer").await;
    let (reader_database, reader) = side("replica").await;
    let stores = RoutedStores {
        writer,
        reader,
        availability: Arc::new(Availability::default()),
    };
    let store = PostgresTeamInfoStore { stores: &stores };
    assert_eq!(
        team_alias(&store).await,
        Some(JsonData::String(String::from("replica")))
    );
    stores
        .availability
        .reader_unavailable
        .store(true, Ordering::SeqCst);
    assert_eq!(
        team_alias(&store).await,
        Some(JsonData::String(String::from("writer")))
    );
    drop(stores);
    writer_database.close_async().await.unwrap();
    reader_database.close_async().await.unwrap();
}
