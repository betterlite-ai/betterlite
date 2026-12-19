use std::collections::BTreeMap;

use betterlite_db::key_repository::table::TokenValue;
use betterlite_db::key_user_writes::columns::{UserColumn, UserWrite};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

use crate::key_patch_fields::Row;
use crate::user_bulk_update::error::BulkError;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(crate) async fn database() -> (PostgresFixture, PostgresStore) {
    let input = Environment::parse_from(["bulk-user-update"]);
    let url = input
        .url
        .filter(|url| !url.is_empty())
        .map(SecretString::from);
    let statements = pinned_schema::statements().await.unwrap();
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .unwrap();
    let connection = fixture.options.url.expose_secret().parse().unwrap();
    let pool = Pool::builder(Manager::new(connection, NoTls))
        .build()
        .unwrap();
    (fixture, PostgresStore { pool: Some(pool) })
}

// Only the fields these fixtures send; production uses the host's complete UserColumn mapping.
pub(crate) fn columns(patch: &Row) -> Result<UserWrite, BulkError> {
    let mut columns = BTreeMap::new();
    for key in patch.keys() {
        let column = match key.as_str() {
            "user_alias" => UserColumn::UserAlias,
            "metadata" => UserColumn::Metadata,
            "model_max_budget" => UserColumn::ModelMaxBudget,
            "max_budget" => UserColumn::MaxBudget,
            _ => return Err(BulkError::ResponseShape),
        };
        columns.insert(column, TokenValue::Null);
    }
    Ok(UserWrite(columns))
}

pub(crate) async fn target_database() -> (PostgresFixture, PostgresStore) {
    let (fixture, store) = database().await;
    store
        .session()
        .await
        .unwrap()
        .execute(
            r#"INSERT INTO "LiteLLM_UserTable" ("user_id") VALUES ('target')"#,
            &[],
        )
        .await
        .unwrap();
    (fixture, store)
}
