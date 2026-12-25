#![cfg(test)]

use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::SecretString;
use tokio_postgres::NoTls;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(crate) async fn database() -> (PostgresFixture, Pool) {
    let url = Environment::parse_from(["jwt-team-authorization"])
        .url
        .map(SecretString::from);
    let statements = vec![
        String::from(
            r#"CREATE TABLE "LiteLLM_UserTable" (user_id text PRIMARY KEY, user_role text)"#,
        ),
        String::from(r#"INSERT INTO "LiteLLM_UserTable" (user_id) VALUES ('canonical')"#),
    ];
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .unwrap();
    let pool = Pool::builder(Manager::new(fixture.options.config.clone(), NoTls))
        .max_size(2)
        .build()
        .unwrap();
    (fixture, pool)
}
