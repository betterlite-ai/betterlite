use std::collections::BTreeMap;

use betterlite_env::flag;
use serde::{Deserialize, de::IgnoredAny};

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;

mod tests;

pub const SERVER_NAME_VARIABLE: &str = "LITELLM_MCP_SERVER_NAME";
pub const SERVER_DESCRIPTION_VARIABLE: &str = "LITELLM_MCP_SERVER_DESCRIPTION";
pub const SHORT_PREFIX_VARIABLE: &str = "LITELLM_USE_SHORT_MCP_TOOL_PREFIX";
pub const INCLUDE_CLIENT_ID_VARIABLE: &str = "GENERIC_INCLUDE_CLIENT_ID";
const DEFAULT_SERVER_NAME: &str = "litellm-mcp-server";
const DEFAULT_SERVER_DESCRIPTION: &str = "MCP Server for LiteLLM";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default, rename = "mcp_servers")]
    _servers: BTreeMap<String, Box<Server>>,
    #[serde(default, rename = "litellm_settings")]
    _settings: RawLiteLlm,
    #[serde(default, rename = "general_settings")]
    _client_policy: RawClientPolicy,
}

// The live settings store reads the validated client policy from the original YAML.
#[derive(Debug, Default, Deserialize)]
struct RawClientPolicy {
    #[serde(rename = "mcp_allowed_clients")]
    _allowed_clients: Option<Vec<RawAllowedClient>>,
    #[serde(rename = "mcp_client_id_header")]
    _client_id_header: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawAllowedClient {
    #[serde(rename = "alias")]
    _alias: String,
    #[serde(rename = "value")]
    _value: String,
}

// Boot passes the original alias map to the registry so the first alias for a server wins.
#[derive(Debug, Default, Deserialize)]
struct RawLiteLlm {
    #[serde(rename = "mcp_aliases")]
    _aliases: Option<BTreeMap<String, String>>,
}

// The registry and ID-JAG check read the original server settings from the loaded document.
#[derive(Debug, Deserialize)]
struct Server {
    #[serde(flatten)]
    _settings: IgnoredAny,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub server_name: String,
    pub server_description: String,
    pub short_tool_prefix: bool,
    pub include_client_id: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            server_name: DEFAULT_SERVER_NAME.to_owned(),
            server_description: DEFAULT_SERVER_DESCRIPTION.to_owned(),
            short_tool_prefix: false,
            include_client_id: false,
        }
    }
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let short_text = lookup.lookup(SHORT_PREFIX_VARIABLE).unwrap_or_default();
        let include_text = lookup
            .lookup(INCLUDE_CLIENT_ID_VARIABLE)
            .unwrap_or_default();
        Ok(Settings {
            server_name: lookup
                .lookup(SERVER_NAME_VARIABLE)
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| DEFAULT_SERVER_NAME.to_owned()),
            server_description: lookup
                .lookup(SERVER_DESCRIPTION_VARIABLE)
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| DEFAULT_SERVER_DESCRIPTION.to_owned()),
            short_tool_prefix: flag(SHORT_PREFIX_VARIABLE, &short_text)?.unwrap_or(false),
            include_client_id: flag(INCLUDE_CLIENT_ID_VARIABLE, &include_text)?.unwrap_or(false),
        })
    }
}
