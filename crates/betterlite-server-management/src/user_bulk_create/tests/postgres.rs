use std::future::Future;
use std::panic::{AssertUnwindSafe, resume_unwind};

use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use futures_util::FutureExt as _;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::{Config, NoTls};
use uuid::Uuid;

use crate::user_bulk_create::fixtures::database::SCHEMA;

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
    let fixture = PostgresFixture::provision_with_statements(
        url.as_ref(),
        vec![
            "CREATE SCHEMA b793_template; SET search_path TO b793_template;".to_owned(),
            SCHEMA.to_owned(),
        ],
    )
    .resolve()
    .await
    .unwrap();
    let outcome = AssertUnwindSafe(in_schema(&fixture, test))
        .catch_unwind()
        .await;
    fixture.close_async().await.unwrap();
    if let Err(panic) = outcome {
        resume_unwind(panic);
    }
}

async fn in_schema<Test, Fut>(fixture: &PostgresFixture, test: Test)
where
    Test: FnOnce(Pool) -> Fut,
    Fut: Future<Output = ()>,
{
    let schema = format!("b793_{}", Uuid::new_v4().simple());
    let mut config: Config = fixture.options.url.expose_secret().parse().unwrap();
    config.options(format!("-c search_path={schema}"));
    let pool = Pool::builder(Manager::new(config, NoTls))
        .max_size(4)
        .build()
        .unwrap();
    pool.get()
        .await
        .unwrap()
        .batch_execute(&format!("ALTER SCHEMA b793_template RENAME TO {schema}"))
        .await
        .unwrap();
    test(pool.clone()).await;
    pool.close();
}
