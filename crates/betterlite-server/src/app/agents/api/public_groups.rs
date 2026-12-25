use std::sync::{Arc, PoisonError, RwLock};

use betterlite_config::sections::agent_search::Settings as AgentSearchSettings;
use betterlite_config::types::Config;
use betterlite_server_mcp::agent_credentials::response::JwtAgentSettings;
use betterlite_server_mcp::agent_endpoints::admin_actions::ports::PublicGroupStore;
use betterlite_server_mcp::agent_endpoints::agent_reads::AgentListSettings;

// litellm.public_agent_groups: one value the list route reads and both make_public routes write
#[derive(Clone, Default)]
pub struct PublicAgentGroups {
    // both ports read it synchronously and nothing holds it across an await, so a std lock fits
    pub current: Arc<RwLock<Option<Vec<String>>>>,
}

impl PublicAgentGroups {
    // seeded once from litellm_settings.public_agent_groups; make_public then replaces it in memory, as LiteLLM does
    #[must_use]
    pub fn new(config: &Config) -> Self {
        Self {
            current: Arc::new(RwLock::new(
                config.sections.agent_routes.public_agent_groups.clone(),
            )),
        }
    }
}

impl PublicGroupStore for PublicAgentGroups {
    fn groups(&self) -> Option<Vec<String>> {
        self.current
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn set_groups(&self, groups: Vec<String>) {
        *self.current.write().unwrap_or_else(PoisonError::into_inner) = Some(groups);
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
