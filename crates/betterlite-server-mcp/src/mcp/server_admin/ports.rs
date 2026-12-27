use std::collections::BTreeMap;
use std::fmt::{self, Debug, Formatter};

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_db::mcp_server_encoding::request::FieldsSet;
use betterlite_db::oauth_token_resolution::TokenResolutionError;
use betterlite_mcp::registry::resolution::{DbLookup, LookupFuture, ResolveError};
use betterlite_mcp::registry_reload::error::MutationError;
use betterlite_mcp::server_payload::request::{NewMCPServerRequest, UpdateMCPServerRequest};

use crate::mcp::server_writes::{CreatedServer, DeletedServer, ServerWriteError, UpdatedServer};
use crate::proxy_config_state::error::ConfigStateError;

// The whole stored proxy configuration, the value ProxyConfig.get_config hands back
pub type StoredConfig = BTreeMap<String, JsonValue>;

// Only the supplied keys participate in a partial write, even after defaults and normalization.
#[derive(Clone)]
pub struct ValidatedUpdate {
    pub payload: Box<UpdateMCPServerRequest>,
    pub fields_set: FieldsSet,
    pub oversized: Option<String>,
}

impl Debug for ValidatedUpdate {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ValidatedUpdate")
            .finish_non_exhaustive()
    }
}

// B4711's reads and B4712's writes; the implementation encodes each payload as an McpServerRequest
#[async_trait]
pub trait McpServerStore: Send + Sync {
    async fn get_server(&self, server_id: &str) -> Result<Option<McpServerTable>, McpTableError>;

    async fn get_all_servers(&self) -> Result<Vec<McpServerTable>, McpTableError>;

    async fn create(
        &self,
        payload: &NewMCPServerRequest,
        touched_by: &str,
    ) -> Result<CreatedServer, ServerWriteError>;

    async fn update(
        &self,
        payload: &UpdateMCPServerRequest,
        touched_by: &str,
        fields_set: &FieldsSet,
    ) -> Result<UpdatedServer, ServerWriteError>;

    async fn delete(&self, server_id: &str) -> Result<Option<DeletedServer>, ServerWriteError>;
}

// B6765's RegistryMutator, reduced to the calls these routes make so the port stays object-safe
#[async_trait]
pub trait McpRegistryAdmin: Send + Sync {
    async fn add(&self, server: &McpServerTable) -> Result<(), MutationError>;

    async fn update(&self, server: &McpServerTable) -> Result<(), MutationError>;

    async fn remove(&self, server: &DeletedServer) -> Result<(), MutationError>;

    async fn reload(&self) -> Result<(), MutationError>;
}

// B4715's mint-relevant token identity and its purge of the cached per-user tokens
#[async_trait]
pub trait McpTokenMaintenance: Send + Sync {
    fn identity_changed(&self, before: &McpServerTable, after: &McpServerTable) -> bool;

    async fn purge(&self, server_id: &str) -> Result<usize, TokenResolutionError>;
}

// LiteLLM's ProxyConfig.get_config and save_config, implemented by B8627 over B8380's ProxyConfigState
#[async_trait]
pub trait ConfigStore: Send + Sync {
    async fn get_config(&self) -> Result<StoredConfig, ConfigStateError>;

    async fn save_config(&self, config: StoredConfig) -> Result<(), ConfigStateError>;
}

// The live RegistrySettings.public_mcp_servers list B10162 owns; set must change the next public read
#[async_trait]
pub trait PublicServerSetting: Send + Sync {
    async fn get(&self) -> Vec<String>;

    async fn set(&self, ids: Vec<String>);
}

// B4731's resolve_server takes a DbLookup; this adapter boxes the port's async read into one
pub(crate) struct StoreLookup<'store>(pub(crate) &'store dyn McpServerStore);

impl DbLookup for StoreLookup<'_> {
    fn db_table<'lookup>(
        &'lookup self,
        server_id: &'lookup str,
    ) -> LookupFuture<'lookup, Option<McpServerTable>> {
        Box::pin(async move {
            self.0
                .get_server(server_id)
                .await
                .map_err(ResolveError::from)
        })
    }
}
