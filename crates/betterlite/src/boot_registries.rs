use std::error::Error as StdError;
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
        Box::pin(async move {
            load_configured_tools(
                &self.mcp.tools,
                &self.python_hooks,
                Some(self.tool_entries.as_slice()),
                config_file_path,
            )
            .await
            .map_err(|source| step("mcp_tools", source))
        })
    }

    fn agents<'config>(
        &'config self,
        agents: &'config JsonValue,
    ) -> BoxFuture<'config, Result<(), ConfigBootError>> {
        Box::pin(async move {
            let entries = agent_entries(agents)?;
            self.agents
                .load_agents_from_config(Some(&entries))
                .map_err(|source| step("agents", source))
        })
    }

    fn mcp_servers<'config>(
        &'config self,
        servers: &'config JsonValue,
        mcp_aliases: Option<&'config JsonValue>,
    ) -> BoxFuture<'config, Result<(), ConfigBootError>> {
        Box::pin(async move {
            self.mcp
                .load_servers_from_config(servers, mcp_aliases)
                .await
                .map_err(|source| step("mcp_servers", source))
        })
    }

    fn vector_stores<'config>(
        &'config self,
        _registry: &'config JsonValue,
    ) -> BoxFuture<'config, Result<(), ConfigBootError>> {
        let key = "vector_store_registry";
        Box::pin(async move { Err(step(key, BootRegistryError::NotBuilt { key })) })
    }
}

fn step<E>(key: &'static str, source: E) -> ConfigBootError
where
    E: StdError + Send + Sync + 'static,
{
    ConfigBootError::Step {
        step: key,
        source: Box::new(source),
    }
}

fn agent_entries(config: &JsonValue) -> Result<Vec<Json>, ConfigBootError> {
    let JsonValue::Array(items) = config else {
        return Err(step("agents", AgentRegistryError::NotAListOfDictionaries));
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
