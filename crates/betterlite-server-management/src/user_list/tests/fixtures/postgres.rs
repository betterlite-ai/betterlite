#![cfg(test)]

use async_trait::async_trait;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser as _;
use deadpool_postgres::{Manager, Pool};
use secrecy::SecretString;
use std::sync::Mutex;
use tokio_postgres::NoTls;

use crate::user_list::UserListStore;
use crate::user_list::error::UserListError;
use crate::user_list::postgres::PostgresUserList;
use crate::user_list::query::UserListQuery;

#[derive(clap::Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(crate) struct Database {
    fixture: PostgresFixture,
    pub(crate) store: PostgresStore,
}

impl Database {
    pub(crate) async fn open() -> Self {
        let env = Environment::parse_from(["b796-tests"]);
        let url = env.url.map(SecretString::from);
        let fixture = PostgresFixture::provision_with_statements(
            url.as_ref(),
            catalog_statements(&PACKAGED_CATALOGS).unwrap(),
        )
        .resolve()
        .await
        .unwrap();
        let pool = Pool::builder(Manager::new(fixture.options.config.clone(), NoTls))
            .max_size(4)
            .build()
            .unwrap();
        Self {
            fixture,
            store: PostgresStore { pool: Some(pool) },
        }
    }
    pub(crate) async fn close(self) {
        self.store.pool.as_ref().unwrap().close();
        self.fixture.close_async().await.unwrap();
    }
    pub(crate) async fn seed(&self) {
        let client = self.store.session().await.unwrap();
        client
            .batch_execute(include_str!("seed.sql"))
            .await
            .unwrap();
    }
}

pub(crate) struct RacingStore<'store> {
    pub(crate) inner: PostgresUserList<'store>,
    pub(crate) calls: Mutex<Vec<String>>,
}

#[async_trait]
impl UserListStore for RacingStore<'_> {
    async fn page(
        &self,
        query: &UserListQuery,
        order: &str,
    ) -> Result<Vec<LiteLLMUserTable>, UserListError> {
        self.calls.lock().unwrap().push(String::from("page"));
        let rows = self.inner.page(query, order).await?;
        let client = self.inner.store.session().await.unwrap();
        client
            .execute(
                "INSERT INTO \"LiteLLM_UserTable\" (\"user_id\") VALUES ('new')",
                &[],
            )
            .await
            .unwrap();
        Ok(rows)
    }
    async fn count(&self, query: &UserListQuery) -> Result<i64, UserListError> {
        self.calls.lock().unwrap().push(String::from("count"));
        self.inner.count(query).await
    }
    async fn key_count(&self, user_id: &str) -> Result<i64, UserListError> {
        self.calls.lock().unwrap().push(user_id.to_owned());
        let result = self.inner.key_count(user_id).await?;
        if user_id == "Alpha" {
            let client = self.inner.store.session().await.unwrap();
            client.execute("INSERT INTO \"LiteLLM_VerificationToken\" (\"token\",\"user_id\") VALUES ('racing-key','alpha-tail')", &[]).await.unwrap();
        }
        Ok(result)
    }
}
