use async_trait::async_trait;
use betterlite_db::auxiliary_repository::bindings::ClaudeCodePluginTable;
use betterlite_db::auxiliary_repository::repository::{
    PrismaTableRepository, TableAccess, TableError,
};
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::errors::backend;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use chrono::NaiveDateTime;
use serde::Deserialize;
use tokio_postgres::Row;

const ENABLED_PLUGINS_SQL: &str = "SELECT id, name, manifest_json, enabled, created_at, updated_at \
    FROM \"LiteLLM_ClaudeCodePluginTable\" WHERE enabled = TRUE";

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct PluginRow {
    pub id: String,
    pub name: String,
    pub manifest_json: Option<String>,
    pub enabled: bool,
    pub created_at: Option<NaiveDateTime>,
    pub updated_at: Option<NaiveDateTime>,
}

#[async_trait]
pub trait PluginTable: Send + Sync {
    async fn enabled_plugins(&self) -> Result<Vec<PluginRow>, TableError>;
}

pub struct PostgresPluginTable {
    pub stores: RoutedStores,
}

impl PostgresPluginTable {
    fn access(&self) -> Result<TableAccess<'_>, TableError> {
        PrismaTableRepository::new(
            Some(self.stores.client()),
            redis_config_change_publisher(None),
            ClaudeCodePluginTable,
        )
        .access()
        .map_err(TableError::Database)
    }
}

#[async_trait]
impl PluginTable for PostgresPluginTable {
    async fn enabled_plugins(&self) -> Result<Vec<PluginRow>, TableError> {
        let access = self.access()?;
        let session = access.read.session().await.map_err(TableError::Database)?;
        let rows = session
            .query(ENABLED_PLUGINS_SQL, &[])
            .await
            .map_err(|source| TableError::Database(backend(source)))?;
        rows.iter().map(decode_row).collect()
    }
}

fn decode_row(row: &Row) -> Result<PluginRow, TableError> {
    let id: String = row
        .try_get("id")
        .map_err(|source| TableError::Database(backend(source)))?;
    let name: String = row
        .try_get("name")
        .map_err(|source| TableError::Database(backend(source)))?;
    let manifest_json: Option<String> = row
        .try_get("manifest_json")
        .map_err(|source| TableError::Database(backend(source)))?;
    let enabled: bool = row
        .try_get("enabled")
        .map_err(|source| TableError::Database(backend(source)))?;
    let created_at: Option<NaiveDateTime> = row
        .try_get("created_at")
        .map_err(|source| TableError::Database(backend(source)))?;
    let updated_at: Option<NaiveDateTime> = row
        .try_get("updated_at")
        .map_err(|source| TableError::Database(backend(source)))?;
    Ok(PluginRow {
        id,
        name,
        manifest_json,
        enabled,
        created_at,
        updated_at,
    })
}
