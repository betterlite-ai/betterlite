use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::public_discovery::stored_public_mcp_servers;
use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::credential_contracts::byok_cache::{
    BYOK_CREDENTIAL_CACHE_MAX_SIZE, BYOK_CREDENTIAL_CACHE_TTL_SECS, ByokCredentialCache,
    SystemClock,
};
use betterlite_mcp::discovery_slots::settings::DiscoverySettings;
use betterlite_mcp::registry::public_list::PublicServersSource;

use super::error::McpRegistryError;
use super::parts::{collaborators, prefix_policy, readers};
use super::ports::{HttpMetadataFetcher, InstructionsCacheCell, ToolListerCell};
use super::{McpRegistry, McpRegistryInputs};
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
        self.overrides
            .current(PUBLIC_MCP_SERVERS, &self.startup, stored_public_mcp_servers)
    }

    fn set(&self, ids: Vec<String>) {
        let stored = JsonValue::Array(ids.into_iter().map(JsonValue::String).collect());
        self.overrides.set(PUBLIC_MCP_SERVERS, stored);
    }
}

impl McpRegistry {
    // the proxy's registry reads and writes its public list in the store the database sync writes
    pub fn over_store<L>(
        inputs: McpRegistryInputs<'_, L>,
        overrides: Arc<RuntimeOverrides>,
    ) -> Result<Self, McpRegistryError>
    where
        L: EnvironmentLookup,
    {
        let discovery = DiscoverySettings::from_lookup(inputs.environment)?;
        let fetcher = HttpMetadataFetcher {
            client: Arc::clone(&inputs.http),
        };
        let discovered = &inputs.config.sections.public_discovery;
        let public = Arc::new(OverridePublicServers {
            overrides,
            startup: discovered.public_mcp_servers.clone().unwrap_or_default(),
        });
        let held = readers(inputs.config, &fetcher, &discovery, &inputs.tasks, public)?;
        let prefixes = prefix_policy(inputs.config);
        let parts = collaborators(inputs, fetcher, discovery, &held);
        Ok(Self {
            servers: held.servers,
            config_servers: RwLock::default(),
            tools: held.tools,
            owners: held.owners,
            oauth_metadata: held.oauth_metadata,
            byok_credentials: Arc::new(ByokCredentialCache {
                max_size: BYOK_CREDENTIAL_CACHE_MAX_SIZE,
                ttl: Duration::from_secs(BYOK_CREDENTIAL_CACHE_TTL_SECS),
                clock: Box::new(SystemClock),
                entries: Mutex::default(),
            }),
            lists: held.lists,
            instructions: Arc::new(InstructionsCacheCell::default()),
            lister: Arc::new(ToolListerCell::default()),
            slots: held.slots,
            prefixes,
            parts,
        })
    }
}
