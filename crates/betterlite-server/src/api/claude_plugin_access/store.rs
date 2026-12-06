use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::api::claude_plugin_policy::{PluginWhere, PluginWhereBranch};
use betterlite_db::auxiliary_repository::bindings::ClaudeCodePluginTable;
use betterlite_db::auxiliary_repository::repository::{
    PrismaClient, PrismaTableRepository, TableError,
};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use tokio_postgres::Row;
use tokio_postgres::types::ToSql;

const ALL_SQL: &str = "SELECT name, version, description, manifest_json, enabled FROM \"LiteLLM_ClaudeCodePluginTable\"";

const ENABLED_SQL: &str = "SELECT name, version, description, manifest_json, enabled FROM \"LiteLLM_ClaudeCodePluginTable\" WHERE enabled = TRUE";

// SkillVisibility.where(): the enabled branch plus the granted names find_many gets as name in [...]
const VISIBLE_SQL: &str = "SELECT name, version, description, manifest_json, enabled FROM \"LiteLLM_ClaudeCodePluginTable\" WHERE enabled = TRUE OR name = ANY($1::text[])";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredMarketplacePlugin {
    pub(crate) name: String,
    pub(crate) version: Option<String>,
    pub(crate) description: Option<String>,
    pub(crate) manifest_json: Option<String>,
    pub(crate) enabled: bool,
}

#[async_trait]
pub(crate) trait ClaudePluginAccessStore: Send + Sync {
    async fn list(&self, filter: &PluginWhere) -> Result<Vec<StoredMarketplacePlugin>, TableError>;
}

pub(crate) struct PostgresPluginAccessStore {
    store: Arc<PostgresStore>,
    availability: Availability,
}

impl PostgresPluginAccessStore {
    pub(crate) fn new(store: Arc<PostgresStore>) -> Self {
        Self {
            store,
            availability: Availability::default(),
        }
    }
}

#[async_trait]
impl ClaudePluginAccessStore for PostgresPluginAccessStore {
    async fn list(&self, filter: &PluginWhere) -> Result<Vec<StoredMarketplacePlugin>, TableError> {
        let client = PrismaClient {
            writer: self.store.as_ref(),
            reader: self.store.as_ref(),
            availability: &self.availability,
        };
        let repository = PrismaTableRepository::new(
            Some(client),
            redis_config_change_publisher(None),
            ClaudeCodePluginTable,
        );
        let access = repository.access().map_err(TableError::Database)?;
        let session = access.read.session().await.map_err(TableError::Database)?;
        let rows = if filter.any.is_some() {
            let names = granted_names(filter);
            let parameters: [&(dyn ToSql + Sync); 1] = [&names];
            session.query(VISIBLE_SQL, &parameters).await
        } else if filter.enabled == Some(true) {
            session.query(ENABLED_SQL, &[]).await
        } else {
            session.query(ALL_SQL, &[]).await
        }
        .map_err(stored_error)?;
        rows.iter().map(decode_row).collect()
    }
}

fn granted_names(filter: &PluginWhere) -> Vec<String> {
    let mut names = Vec::new();
    for branch in filter.any.iter().flatten() {
        if let PluginWhereBranch::Name { name } = branch {
            names.extend(name.names.iter().cloned());
        }
    }
    names
}

fn decode_row(row: &Row) -> Result<StoredMarketplacePlugin, TableError> {
    Ok(StoredMarketplacePlugin {
        name: row.try_get("name").map_err(stored_error)?,
        version: row.try_get("version").map_err(stored_error)?,
        description: row.try_get("description").map_err(stored_error)?,
        manifest_json: row.try_get("manifest_json").map_err(stored_error)?,
        enabled: row.try_get("enabled").map_err(stored_error)?,
    })
}

fn stored_error(source: tokio_postgres::Error) -> TableError {
    TableError::Database(backend(source))
}
