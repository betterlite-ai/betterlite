use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_config::sections::mcp_toolset_storage::MCPToolset;
use betterlite_core::api::responses_mcp_selection::ports::{
    McpServerRegistry, ToolsetCatalog, ToolsetPermissionSource,
};
use betterlite_mcp::server_record::MCPServer;

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub(super) struct ScriptError {
    pub(super) message: String,
}

pub(super) struct FakeRegistry {
    servers: Vec<MCPServer>,
    reads: Mutex<usize>,
}

impl FakeRegistry {
    pub(super) fn new(servers: Vec<MCPServer>) -> Self {
        Self {
            servers,
            reads: Mutex::new(0),
        }
    }

    pub(super) fn reads(&self) -> usize {
        *self.reads.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl McpServerRegistry for FakeRegistry {
    fn registered_servers(&self) -> Vec<MCPServer> {
        let mut reads = self.reads.lock().unwrap_or_else(PoisonError::into_inner);
        *reads = reads.saturating_add(1);
        drop(reads);
        self.servers.clone()
    }
}

pub(super) struct FakeCatalog {
    database: bool,
    found: Vec<String>,
    errors: BTreeMap<String, String>,
    lookups: Mutex<Vec<String>>,
}

impl FakeCatalog {
    pub(super) fn new(
        database: bool,
        found: Vec<String>,
        errors: BTreeMap<String, String>,
    ) -> Self {
        Self {
            database,
            found,
            errors,
            lookups: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn lookups(&self) -> Vec<String> {
        self.lookups
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

fn toolset(name: &str) -> MCPToolset {
    MCPToolset {
        toolset_id: format!("id-{name}"),
        toolset_name: name.to_owned(),
        description: None,
        tools: Vec::new(),
        created_at: None,
        created_by: None,
        updated_at: None,
        updated_by: None,
    }
}

#[async_trait]
impl ToolsetCatalog for FakeCatalog {
    type Error = ScriptError;

    fn has_database(&self) -> bool {
        self.database
    }

    async fn toolset_by_name_cached(&self, name: &str) -> Result<Option<MCPToolset>, ScriptError> {
        self.lookups
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(name.to_owned());
        if let Some(message) = self.errors.get(name) {
            return Err(ScriptError {
                message: message.clone(),
            });
        }
        let found = self.found.iter().any(|candidate| candidate == name);
        Ok(found.then(|| toolset(name)))
    }
}

pub(super) struct FakePermissions {
    permissions: BTreeMap<String, Vec<String>>,
    error: Option<String>,
    database: bool,
}

impl FakePermissions {
    pub(super) fn new(
        permissions: BTreeMap<String, Vec<String>>,
        error: Option<String>,
        database: bool,
    ) -> Self {
        Self {
            permissions,
            error,
            database,
        }
    }
}

#[async_trait]
impl ToolsetPermissionSource for FakePermissions {
    type Error = ScriptError;

    async fn resolve_toolset_permissions(
        &self,
        _toolset_ids: &[String],
    ) -> Result<BTreeMap<String, Vec<String>>, ScriptError> {
        // resolve_toolset_tool_permissions returns {} without a database client
        if !self.database {
            return Ok(BTreeMap::new());
        }
        match &self.error {
            Some(message) => Err(ScriptError {
                message: message.clone(),
            }),
            None => Ok(self.permissions.clone()),
        }
    }
}
