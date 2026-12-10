#![cfg(test)]

use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(crate) async fn database() -> (PostgresFixture, Pool) {
    let url = Environment::parse_from(["signup-tests"])
        .url
        .map(SecretString::from);
    let schema = "CREATE TABLE \"LiteLLM_TeamTable\" (team_id TEXT PRIMARY KEY, budget TEXT); INSERT INTO \"LiteLLM_TeamTable\" VALUES ('a',NULL),('b',NULL),('c',NULL); CREATE TABLE \"LiteLLM_OrganizationTable\" (organization_id TEXT PRIMARY KEY); INSERT INTO \"LiteLLM_OrganizationTable\" VALUES ('org');";
    let database =
        PostgresFixture::provision_with_statements(url.as_ref(), vec![schema.to_owned()])
            .resolve()
            .await
            .unwrap();
    let pool = Pool::builder(Manager::new(
        database.options.url.expose_secret().parse().unwrap(),
        NoTls,
    ))
    .max_size(2)
    .build()
    .unwrap();
    (database, pool)
}

pub(crate) async fn stored_budgets(pool: &Pool) -> Vec<Option<String>> {
    let client = pool.get().await.unwrap();
    let rows = client
        .query(
            "SELECT budget FROM \"LiteLLM_TeamTable\" ORDER BY team_id",
            &[],
        )
        .await
        .unwrap();
    rows.iter().map(|row| row.get(0)).collect()
}
