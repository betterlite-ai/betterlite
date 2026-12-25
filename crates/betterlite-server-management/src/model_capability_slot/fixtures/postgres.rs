#![cfg(test)]

use super::super::member::{Catalog, MemberPolicy};
use super::super::{SlotError, SlotTransaction};
use crate::model_team_assignment::error::ModelTeamAssignmentError;
use crate::model_team_assignment::types::ConfigChangePublisher;
use async_trait::async_trait;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::SecretString;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use tokio_postgres::NoTls;
use uuid::Uuid;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub struct Database {
    pub store: PostgresStore,
    pub publishes: AtomicUsize,
    pub team_checks: AtomicUsize,
    pub catalog: Catalog,
    pub postgres: Option<PostgresFixture>,
}

impl Database {
    pub async fn new() -> Self {
        let (postgres, schema) = provision().await;
        let mut config = postgres.options.config.clone();
        config.options(format!("-c search_path={schema}"));
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(4)
            .build()
            .unwrap();
        let db = Self {
            store: PostgresStore { pool: Some(pool) },
            publishes: AtomicUsize::new(0),
            team_checks: AtomicUsize::new(0),
            catalog: Catalog {
                models: Vec::new(),
                router_aliases: Vec::new(),
                global_aliases: Vec::new(),
            },
            postgres: Some(postgres),
        };
        db.execute("INSERT INTO \"LiteLLM_TeamTable\" (team_id) VALUES ('team')")
            .await;
        db
    }
    pub async fn execute(&self, sql: &str) {
        self.store
            .session()
            .await
            .unwrap()
            .batch_execute(sql)
            .await
            .unwrap();
    }
    pub async fn count(&self) -> i64 {
        self.store
            .session()
            .await
            .unwrap()
            .query_one("SELECT count(*) FROM \"LiteLLM_ProxyModelTable\"", &[])
            .await
            .unwrap()
            .get(0)
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        if let Some(pool) = &self.store.pool {
            pool.close();
        }
        if let Some(postgres) = self.postgres.take() {
            thread::scope(|scope| {
                scope
                    .spawn(move || postgres.close().unwrap())
                    .join()
                    .unwrap();
            });
        }
    }
}

#[async_trait]
impl ConfigChangePublisher for Database {
    async fn publish(&self, object_type: &str) -> Result<(), ModelTeamAssignmentError> {
        assert_eq!(object_type, "litellm_proxymodeltable");
        assert_eq!(self.count().await, 1);
        self.publishes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[async_trait]
impl MemberPolicy for Database {
    async fn authorize_team(&self, team: &LiteLLMTeamTable) -> Result<(), SlotError> {
        self.team_checks.fetch_add(1, Ordering::SeqCst);
        assert_eq!(team.fields.base.team_id, "team");
        Ok(())
    }
    async fn authorize_dependencies(
        &self,
        transaction: &dyn SlotTransaction,
        _team: &LiteLLMTeamTable,
    ) -> Result<(), SlotError> {
        assert!(transaction.team("team").await?.is_some());
        Ok(())
    }
}

async fn provision() -> (PostgresFixture, String) {
    let url = Environment::parse_from(["b834"])
        .url
        .map(SecretString::from);
    let schema = format!("slot_{}", Uuid::new_v4().simple());
    let mut statements = vec![
        format!("CREATE SCHEMA {schema}"),
        format!("SET search_path TO {schema}"),
    ];
    statements.extend(catalog_statements(&PACKAGED_CATALOGS).unwrap());
    let postgres = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .unwrap();
    (postgres, schema)
}
