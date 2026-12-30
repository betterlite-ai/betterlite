use std::collections::BTreeSet;
use std::convert::Infallible;
use std::error::Error as StdError;
use std::future::Future;
use std::sync::{Arc, Mutex, RwLock};

use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_prompts::arguments::json::Object;
use indexmap::IndexMap;
use thiserror::Error;

use super::cleanup::{ConfigOrigin, Registrations};
use crate::openapi_tools::tool::OpenApiToolConfig;
use crate::registry::servers::SharedRegistry;
use crate::registry::tool_owner::ToolOwners;
use crate::server_record::MCPServer;
use crate::tool_registry::handler::LocalTool;
use crate::tools::schemas::McpTool;
use crate::wire_compat::errors::UpstreamAuthError;

pub type SharedToolOwners = Arc<RwLock<ToolOwners>>;
pub type SharedRegistrations = Arc<Mutex<Registrations>>;

pub trait ServerRows: Send + Sync {
    fn find_active(
        &self,
    ) -> impl Future<Output = Result<Vec<McpServerTable>, McpTableError>> + Send;
}

pub trait ToolRegistrySink: Send + Sync {
    fn prepare(
        &self,
        name: &str,
        description: &str,
        input_schema: Object,
        config: OpenApiToolConfig,
    ) -> Arc<LocalTool>;
    fn registrations(&self) -> &SharedRegistrations;
    fn publish_tools(&self, change: ToolChange, owners: &SharedToolOwners);
    // The definition a config load installed last for this ID, compared by identity.
    fn config_generation(&self, server_id: &str) -> Option<Arc<ConfigOrigin>>;
}

pub type ServerTools = IndexMap<String, Arc<LocalTool>>;

pub(super) struct Names {
    pub(super) prefixes: Vec<String>,
    pub(super) tool_prefix: String,
    pub(super) name: String,
}

#[derive(Default)]
pub struct ServerNames {
    pub(super) config: IndexMap<String, Names>,
    pub(super) database: IndexMap<String, Names>,
}

pub type StagedTools = IndexMap<String, ServerTools>;

pub enum ToolChange {
    RetireConfig(String),
    Configure(StagedTools, ServerNames),
    Stage(StagedTools),
    Names(ServerNames),
    Reload(StagedTools, ServerNames),
    Install(String, ServerTools, ServerNames),
    Remove { id: String, names: BTreeSet<String> },
}

// Merges a stored DCR client into the live config entry, as both config loads and reloads do.
pub struct LiveHydration<'dcr, H, T> {
    pub inner: &'dcr H,
    pub generations: &'dcr T,
    pub registry: SharedRegistry,
}

pub trait CacheInvalidator: Send + Sync {
    fn invalidate_server(&self, server_id: &str);
}

#[derive(Debug, Error)]
pub enum ToolListError<Cause = Infallible> {
    #[error("MCP discovery failed: {0}")]
    Listing(#[source] Cause),
    #[error("invalid MCP discovery result")]
    Decode(#[from] serde_json::Error),
    #[error(transparent)]
    UpstreamAuth(#[from] UpstreamAuthError),
    #[error("{0}")]
    Failed(String),
}

pub trait ToolLister: Send + Sync {
    type Cause: StdError + Send + Sync + 'static;
    fn list_tools(
        &self,
        server: &MCPServer,
    ) -> impl Future<Output = Result<Vec<McpTool>, ToolListError<Self::Cause>>> + Send;
}
