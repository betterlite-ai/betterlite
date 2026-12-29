use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::error::Error as StdError;
use std::future::Future;
use std::sync::{Arc, RwLock};

use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_prompts::arguments::json::Object;
use indexmap::IndexMap;
use thiserror::Error;

use crate::config_loader::ports::OpenApiToolSink;
use crate::openapi_tools::tool::OpenApiToolConfig;
use crate::registry::tool_owner::ToolOwners;
use crate::server_record::MCPServer;
use crate::tool_registry::handler::LocalTool;
use crate::tool_registry::registry::ToolRegistry;
use crate::tools::schemas::McpTool;
use crate::wire_compat::errors::UpstreamAuthError;

pub type SharedToolOwners = Arc<RwLock<ToolOwners>>;

pub trait ServerRows: Send + Sync {
    fn find_active(
        &self,
    ) -> impl Future<Output = Result<Vec<McpServerTable>, McpTableError>> + Send;
}

pub trait ToolRegistrySink: OpenApiToolSink {
    fn prepare(
        &self,
        name: &str,
        description: &str,
        input_schema: Object,
        config: OpenApiToolConfig,
    ) -> Arc<LocalTool>;
    fn revision(&self) -> Arc<()>;
    fn publish_tools(&self, change: ToolChange, owners: &SharedToolOwners);
}

#[derive(Default)]
pub struct ServerTools {
    pub tools: IndexMap<String, Arc<LocalTool>>,
    pub(super) routes: BTreeSet<String>,
}

pub(super) struct Names {
    pub(super) prefix: String,
    pub(super) known: BTreeSet<String>,
}

#[derive(Default)]
pub struct ServerNames {
    pub(super) config: IndexMap<String, Names>,
    pub(super) database: IndexMap<String, Names>,
}

pub type StagedTools = IndexMap<String, ServerTools>;

pub enum ToolChange {
    Reload(StagedTools, ServerNames),
    Install(String, ServerTools, ServerNames),
    Remove {
        id: String,
        prefix: Option<String>,
        names: BTreeSet<String>,
    },
}

#[derive(Default)]
pub struct Registrations {
    pub revision: Arc<()>,
    // ConfigLoader reports the exact prefix after registering the handler, including in short-ID mode.
    pending: IndexMap<String, Arc<LocalTool>>,
    configured: StagedTools,
    pub database: StagedTools,
    names: ServerNames,
}

impl Registrations {
    pub fn configure(&mut self, registry: &ToolRegistry, tool: Arc<LocalTool>) {
        install(registry, &tool);
        self.pending.insert(tool.name.clone(), tool);
    }

    pub fn claim(&mut self, name: &str, prefix: &str) {
        let registration = self.configured.entry(prefix.to_owned()).or_default();
        registration.routes.insert(name.to_owned());
        if let Some(tool) = self.pending.shift_remove(name) {
            registration.tools.insert(tool.name.clone(), tool);
        }
    }

    pub fn publish(
        &mut self,
        change: ToolChange,
        registry: &ToolRegistry,
        owners: &mut ToolOwners,
    ) {
        self.revision = Arc::default();
        let mut previous = self.visible();
        match change {
            ToolChange::Reload(staged, names) => {
                self.database = staged;
                self.names = names;
            }
            ToolChange::Install(id, tools, names) => {
                self.database.shift_remove(&id);
                self.database.insert(id, tools);
                self.names = names;
            }
            ToolChange::Remove { id, names, .. } => {
                previous.known.extend(names);
                self.database.shift_remove(&id);
                self.names.database.shift_remove(&id);
            }
        }
        let current = self.visible();
        current.update_handlers(&previous.tools, registry);
        current.update_routes(&previous, owners);
    }

    fn visible(&self) -> Visible {
        let mut visible = Visible::default();
        let mut hidden = BTreeSet::new();
        for (id, names) in &self.names.config {
            if self.names.database.contains_key(id) {
                hidden.insert(&names.prefix);
            } else {
                visible.known.extend(names.known.iter().cloned());
            }
        }
        for names in self.names.database.values() {
            visible.known.extend(names.known.iter().cloned());
        }
        for (prefix, tools) in &self.configured {
            if !hidden.contains(prefix) {
                visible.include(tools, prefix);
            }
        }
        for (id, tools) in &self.database {
            if let Some(server) = self.names.database.get(id) {
                visible.include(tools, &server.prefix);
            }
        }
        visible
    }
}

#[derive(Default)]
struct Visible {
    tools: IndexMap<String, Arc<LocalTool>>,
    routes: BTreeMap<String, String>,
    claims: BTreeSet<(String, String)>,
    known: BTreeSet<String>,
}

impl Visible {
    fn include(&mut self, server: &ServerTools, owner: &str) {
        for (name, tool) in &server.tools {
            self.tools.insert(name.clone(), Arc::clone(tool));
        }
        for name in &server.routes {
            self.claims.insert((name.clone(), owner.to_owned()));
            self.routes.insert(name.clone(), owner.to_owned());
        }
    }

    fn update_routes(self, previous: &Self, owners: &mut ToolOwners) {
        let stale: BTreeSet<_> = previous.known.difference(&self.known).collect();
        owners
            .mapping
            .retain(|_, owner| !stale.contains(&owner.replace(' ', "_")));
        for (name, prefix) in previous.claims.difference(&self.claims) {
            if owners.mapping.get(name) == Some(prefix) {
                owners.mapping.remove(name);
            }
        }
        // Keep surviving discovery writes. Only a new claim can displace an existing owner.
        for pair in self.routes {
            let fresh = !previous.claims.contains(&pair);
            let (name, prefix) = pair;
            if fresh {
                owners.mapping.insert(name, prefix);
            } else {
                owners.mapping.entry(name).or_insert(prefix);
            }
        }
    }

    fn update_handlers(
        &self,
        previous: &IndexMap<String, Arc<LocalTool>>,
        registry: &ToolRegistry,
    ) {
        for name in previous.keys() {
            if !self.tools.contains_key(name) {
                remove_exact(registry, name);
            }
        }
        for (name, tool) in &self.tools {
            if previous.get(name).is_some_and(|old| Arc::ptr_eq(old, tool)) {
                continue;
            }
            install(registry, tool);
        }
    }
}

fn install(registry: &ToolRegistry, tool: &LocalTool) {
    registry.register_tool(
        &tool.name,
        &tool.description,
        tool.input_schema.clone(),
        Arc::clone(&tool.handler),
    );
}

fn remove_exact(registry: &ToolRegistry, name: &str) {
    // ToolRegistry only removes prefixes. A longer operation can share the entire deleted name.
    let neighbors = registry.list_tools(Some(name));
    let _removed = registry.unregister_tools_with_prefix(name);
    for other in neighbors {
        if other.name != name {
            install(registry, &other);
        }
    }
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
