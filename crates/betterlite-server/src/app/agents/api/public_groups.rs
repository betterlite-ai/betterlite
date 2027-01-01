use std::sync::Arc;

use betterlite_config::sections::agent_search::Settings as AgentSearchSettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_mcp::agent_credentials::response::JwtAgentSettings;
use betterlite_server_mcp::agent_endpoints::admin_actions::ports::PublicGroupStore;
use betterlite_server_mcp::agent_endpoints::agent_reads::AgentListSettings;
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;

use super::group_writer::listed_groups;

const PUBLIC_AGENT_GROUPS: &str = "public_agent_groups";

// litellm.public_agent_groups: the proxy's override store, so make_public, the agent list and the public agent hub read one value
#[derive(Clone, Default)]
pub struct PublicAgentGroups {
    pub overrides: Arc<RuntimeOverrides>,
    // litellm_settings.public_agent_groups as the config loaded it, until a write or a stored row replaces it
    pub seed: Option<Vec<String>>,
}

impl PublicGroupStore for PublicAgentGroups {
    fn groups(&self) -> Option<Vec<String>> {
        self.overrides
            .current(PUBLIC_AGENT_GROUPS, &self.seed, |value| {
                listed_groups(Some(value))
            })
    }

    fn set_groups(&self, groups: Vec<String>) {
        let listed = groups.into_iter().map(JsonValue::String).collect();
        self.overrides
            .set(PUBLIC_AGENT_GROUPS, JsonValue::Array(listed));
    }
}

// The list route's settings: the shared public groups plus what the mount read from config once.
pub struct ServerAgentListSettings {
    pub groups: PublicAgentGroups,
    pub jwt: JwtAgentSettings,
    pub search: AgentSearchSettings,
}

impl AgentListSettings for ServerAgentListSettings {
    fn public_agent_groups(&self) -> Option<Vec<String>> {
        PublicGroupStore::groups(&self.groups)
    }

    fn jwt_agent_settings(&self) -> JwtAgentSettings {
        self.jwt
    }

    fn search_settings(&self) -> AgentSearchSettings {
        self.search.clone()
    }
}
