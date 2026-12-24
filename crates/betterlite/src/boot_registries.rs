use std::error::Error as StdError;
use std::future::ready;
use std::path::Path;
use std::sync::Arc;

use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_auth::agent_registry::AgentRegistryApi as _;
use betterlite_auth::agent_registry::AgentRegistryError;
use betterlite_config::sections::mcp_tools::McpToolEntry;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_server::app::mcp::python_tools::load_configured_tools;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_ops::server_registries::mcp::McpRegistry;

use crate::config_boot::error::ConfigBootError;
use crate::config_boot::non_llm::NonLlmRegistries;
use crate::job_scheduler::BoxFuture;

pub mod error;
mod tests;

#[path = "boot_registries/tests/support.rs"]
pub(crate) mod test_support;

use self::error::BootRegistryError;

pub struct BootRegistries {
    agents: Arc<AgentRegistry>,
    // config.sections.mcp_tools, whose os.environ references the loader already resolved, as LiteLLM resolves the whole config first
    tool_entries: Vec<McpToolEntry>,
    pub mcp: Arc<McpRegistry>,
    python_hooks: Arc<PythonHooks>,
}

impl BootRegistries {
    #[must_use]
    pub const fn new(
        agents: Arc<AgentRegistry>,
        tool_entries: Vec<McpToolEntry>,
        mcp: Arc<McpRegistry>,
        python_hooks: Arc<PythonHooks>,
    ) -> Self {
        Self {
            agents,
            tool_entries,
            mcp,
            python_hooks,
        }
    }
}

impl NonLlmRegistries for BootRegistries {
    fn mcp_tools<'config>(
        &'config self,
        _tools: &'config JsonValue,
        config_file_path: Option<&'config Path>,
    ) -> BoxFuture<'config, Result<(), ConfigBootError>> {
        let entries = Some(self.tool_entries.as_slice());
        let hooks = &self.python_hooks;
        let load = load_configured_tools(&self.mcp.tools, hooks, entries, config_file_path);
        boxed_step("mcp_tools", load)
    }

    fn agents<'config>(
        &'config self,
        agents: &'config JsonValue,
    ) -> BoxFuture<'config, Result<(), ConfigBootError>> {
        boxed_step("agents", async move {
            let entries = agent_entries(agents)?;
            self.agents.load_agents_from_config(Some(&entries))
        })
    }

    fn mcp_servers<'config>(
        &'config self,
        servers: &'config JsonValue,
        mcp_aliases: Option<&'config JsonValue>,
    ) -> BoxFuture<'config, Result<(), ConfigBootError>> {
        let load = self.mcp.load_servers_from_config(servers, mcp_aliases);
        boxed_step("mcp_servers", load)
    }

    fn vector_stores<'config>(
        &'config self,
        _registry: &'config JsonValue,
    ) -> BoxFuture<'config, Result<(), ConfigBootError>> {
        let key = "vector_store_registry";
        boxed_step(key, ready(Err(BootRegistryError::NotBuilt { key })))
    }
}

// a loader future becomes one boot step whose failure names the config key
fn boxed_step<'config, E, Load>(
    key: &'static str,
    load: Load,
) -> BoxFuture<'config, Result<(), ConfigBootError>>
where
    Load: Future<Output = Result<(), E>> + Send + 'config,
    E: StdError + Send + Sync + 'static,
{
    Box::pin(async move {
        load.await.map_err(|source| ConfigBootError::Step {
            step: key,
            source: Box::new(source),
        })
    })
}

fn agent_entries(config: &JsonValue) -> Result<Vec<Json>, AgentRegistryError> {
    let JsonValue::Array(items) = config else {
        return Err(AgentRegistryError::NotAListOfDictionaries);
    };
    Ok(items.iter().map(json_value).collect())
}

fn json_value(value: &JsonValue) -> Json {
    match value {
        JsonValue::Null => Json::Null,
        JsonValue::Bool(flag) => Json::Bool(*flag),
        JsonValue::Number(number) => Json::Number(number.clone()),
        JsonValue::String(text) => Json::Text(text.clone()),
        JsonValue::Array(items) => Json::List(items.iter().map(json_value).collect()),
        JsonValue::Object(fields) => Json::Object(
            fields
                .iter()
                .map(|(key, field)| (key.clone(), json_value(field)))
                .collect(),
        ),
    }
}
