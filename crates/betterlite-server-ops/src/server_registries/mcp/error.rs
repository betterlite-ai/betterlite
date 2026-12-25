use betterlite_env::EnvError;
use betterlite_mcp::config_loader::error::ConfigError;
use betterlite_mcp::registry_reload::error::MutationError;
use betterlite_server_mcp::mcp::upstream_discovery::DiscoveryError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum McpRegistryError {
    #[error(transparent)]
    Settings(#[from] EnvError),
    #[error(transparent)]
    DiscoveryLists(#[from] DiscoveryError),
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Reload(#[from] MutationError),
    #[error("mcp_servers must be a mapping of server names to server settings: {source}")]
    ServersShape {
        #[source]
        source: serde_json::Error,
    },
    #[error("litellm_settings.mcp_aliases must map aliases to server names: {source}")]
    AliasesShape {
        #[source]
        source: serde_json::Error,
    },
    #[error("the MCP {cell} was already installed")]
    AlreadyInstalled { cell: &'static str },
}
