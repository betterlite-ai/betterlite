use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::registry::public_list::PublicServersSource;
use serde::Deserialize as _;

use crate::config_overlay_port::runtime_overrides::RuntimeOverrides;

mod tests;

const PUBLIC_MCP_SERVERS: &str = "public_mcp_servers";

// litellm.public_mcp_servers lives in the override store, so a stored row and make_public change the one value
pub struct OverridePublicServers {
    pub overrides: Arc<RuntimeOverrides>,
    // config.sections.public_discovery's list, read while no row is stored
    pub startup: Vec<String>,
}

impl PublicServersSource for OverridePublicServers {
    fn current(&self) -> Vec<String> {
        // public_discovery reads the key as Option<Vec<String>>, and LiteLLM reads null through `or []`
        self.overrides
            .current(PUBLIC_MCP_SERVERS, &self.startup, |stored| {
                Option::<Vec<String>>::deserialize(stored).map(Option::unwrap_or_default)
            })
    }

    fn set(&self, ids: Vec<String>) {
        let stored = JsonValue::Array(ids.into_iter().map(JsonValue::String).collect());
        self.overrides.set(PUBLIC_MCP_SERVERS, stored);
    }
}
