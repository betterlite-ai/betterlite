use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::Arc;

use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_mcp::server_record::MCPServer;

use crate::management_display_names::{
    DisplayNameError, DisplayNameStore, agent_display_names, key_display_names,
    mcp_server_display_names,
};

// The three display-name batches _responses_for runs concurrently, one port per category
pub trait GroupDisplayNames: Send + Sync {
    fn mcp_server_names(
        &self,
        ids: &[String],
    ) -> impl Future<Output = Result<BTreeMap<String, String>, DisplayNameError>> + Send;

    fn agent_names(
        &self,
        ids: &[String],
    ) -> impl Future<Output = Result<BTreeMap<String, String>, DisplayNameError>> + Send;

    fn key_names(
        &self,
        ids: &[String],
    ) -> impl Future<Output = Result<BTreeMap<String, String>, DisplayNameError>> + Send;
}

// B1645's free functions over one store: config server names first, then the database's, and the registry for agents
pub struct DisplayNames<Store> {
    pub store: Store,
    pub registry: Arc<AgentRegistry>,
    pub config_servers: BTreeMap<String, MCPServer>,
}

impl<Store> GroupDisplayNames for DisplayNames<Store>
where
    Store: DisplayNameStore + Send + Sync,
{
    async fn mcp_server_names(
        &self,
        ids: &[String],
    ) -> Result<BTreeMap<String, String>, DisplayNameError> {
        mcp_server_display_names(&self.store, ids, &self.config_servers).await
    }

    async fn agent_names(
        &self,
        ids: &[String],
    ) -> Result<BTreeMap<String, String>, DisplayNameError> {
        agent_display_names(&self.store, ids, &self.registry).await
    }

    async fn key_names(
        &self,
        ids: &[String],
    ) -> Result<BTreeMap<String, String>, DisplayNameError> {
        key_display_names(&self.store, ids).await
    }
}

// The proxy's own Postgres as B1645's store; a GET only reaches it when a database handle exists
pub struct PostgresDisplayNameStore {
    pub store: Option<Arc<PostgresStore>>,
    pub availability: Availability,
}

impl PostgresDisplayNameStore {
    fn client(&self) -> Option<PrismaClient<'_>> {
        let store = self.store.as_deref()?;
        Some(PrismaClient {
            writer: store,
            reader: store,
            availability: &self.availability,
        })
    }
}

impl DisplayNameStore for PostgresDisplayNameStore {
    async fn mcp_server_names(
        &self,
        ids: BTreeSet<String>,
    ) -> Result<BTreeMap<String, String>, DisplayNameError> {
        let Some(client) = self.client() else {
            return Err(DisplayNameError::Database(DbError::NoDbConnected));
        };
        DisplayNameStore::mcp_server_names(&client, ids).await
    }

    async fn agent_names(
        &self,
        ids: BTreeSet<String>,
    ) -> Result<BTreeMap<String, String>, DisplayNameError> {
        let Some(client) = self.client() else {
            return Err(DisplayNameError::Database(DbError::NoDbConnected));
        };
        DisplayNameStore::agent_names(&client, ids).await
    }

    async fn key_names(
        &self,
        ids: BTreeSet<String>,
    ) -> Result<BTreeMap<String, String>, DisplayNameError> {
        let Some(client) = self.client() else {
            return Err(DisplayNameError::Database(DbError::NoDbConnected));
        };
        DisplayNameStore::key_names(&client, ids).await
    }
}
