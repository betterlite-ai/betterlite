use std::future::Future;
use std::panic::{AssertUnwindSafe, resume_unwind};

use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use futures_util::FutureExt as _;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::{Config, NoTls};
use uuid::Uuid;

const SCHEMA: &str = include_str!("../fixtures/schema.sql");

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(super) async fn with_database<Test, Fut>(test: Test)
where
    Test: FnOnce(Pool) -> Fut,
    Fut: Future<Output = ()>,
{
    let url = Environment::parse_from(["b793-postgres-tests"])
        .url
        .map(SecretString::from);
    let schema = format!("b793_{}", Uuid::new_v4().simple());
    let fixture = PostgresFixture::provision_with_statements(
        url.as_ref(),
        vec![
            format!("CREATE SCHEMA {schema}; SET search_path TO {schema};"),
            SCHEMA.to_owned(),
        ],
    )
    .resolve()
    .await
    .unwrap();
    let mut config: Config = fixture.options.url.expose_secret().parse().unwrap();
    config.options(format!("-c search_path={schema}"));
    let pool = Pool::builder(Manager::new(config, NoTls))
        .max_size(4)
        .build()
        .unwrap();
    let outcome = AssertUnwindSafe(test(pool.clone())).catch_unwind().await;
    pool.close();
    fixture.close_async().await.unwrap();
    if let Err(panic) = outcome {
        resume_unwind(panic);
    }
}
