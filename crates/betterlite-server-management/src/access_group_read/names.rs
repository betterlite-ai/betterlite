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

// Every batch hands its ids to one B1645 free function with the store and, where that function takes one, its own extra field
macro_rules! forward_batch {
    ($method:ident, $function:ident) => {
        async fn $method(
            &self,
            ids: &[String],
        ) -> Result<BTreeMap<String, String>, DisplayNameError> {
            $function(&self.store, ids).await
        }
    };
    ($method:ident, $function:ident, $field:ident) => {
        async fn $method(
            &self,
            ids: &[String],
        ) -> Result<BTreeMap<String, String>, DisplayNameError> {
            $function(&self.store, ids, &self.$field).await
        }
    };
}

impl<Store> GroupDisplayNames for DisplayNames<Store>
where
    Store: DisplayNameStore + Send + Sync,
{
    forward_batch!(mcp_server_names, mcp_server_display_names, config_servers);
    forward_batch!(agent_names, agent_display_names, registry);
    forward_batch!(key_names, key_display_names);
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

// A batch without a database handle is the same error for all three categories
macro_rules! postgres_batch {
    ($method:ident) => {
        async fn $method(
            &self,
            ids: BTreeSet<String>,
        ) -> Result<BTreeMap<String, String>, DisplayNameError> {
            let Some(client) = self.client() else {
                return Err(DisplayNameError::Database(DbError::NoDbConnected));
            };
            DisplayNameStore::$method(&client, ids).await
        }
    };
}

impl DisplayNameStore for PostgresDisplayNameStore {
    postgres_batch!(mcp_server_names);
    postgres_batch!(agent_names);
    postgres_batch!(key_names);
}
