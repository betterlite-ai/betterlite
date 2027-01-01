use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use betterlite_config::loader::EnvironmentLookup;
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

// the registry around the public list source its constructor picked
pub(super) fn assemble<L>(
    inputs: McpRegistryInputs<'_, L>,
    public: Arc<dyn PublicServersSource>,
) -> Result<McpRegistry, McpRegistryError>
where
    L: EnvironmentLookup,
{
    let discovery = DiscoverySettings::from_lookup(inputs.environment)?;
    let fetcher = HttpMetadataFetcher {
        client: Arc::clone(&inputs.http),
    };
    let held = readers(inputs.config, &fetcher, &discovery, &inputs.tasks, public)?;
    let prefixes = prefix_policy(inputs.config);
    let parts = collaborators(inputs, fetcher, discovery, &held);
    Ok(McpRegistry {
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
