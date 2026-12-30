use std::collections::BTreeMap;
use std::sync::Arc;

use super::super::dump::redacted_registry_dump;
use super::super::ports::DcrHydrator;
use crate::discovery_slots::DiscoverySlots;
use crate::discovery_slots::clock::Clock;
use crate::oauth_discovery::fetch::MetadataFetcher;
use crate::registry::servers::{ServerRegistry, SharedRegistry};
use crate::server_build::{BuildError, ServerBuilder};
use crate::server_record::MCPServer;

pub(super) async fn hydrate_dcr_clients<H>(registry: &SharedRegistry, dcr: &H)
where
    H: DcrHydrator,
{
    let server_ids: Vec<String> = registry
        .read()
        .await
        .config_servers
        .keys()
        .cloned()
        .collect();
    for server_id in server_ids {
        let stored = {
            let held = registry.read().await;
            held.config_servers.get(&server_id).cloned()
        };
        let Some(mut server) = stored else {
            continue;
        };
        if !dcr.hydrate(&mut server).await {
            continue;
        }
        {
            let mut table = registry.write().await;
            if let Some(entry) = table.config_servers.get_mut(&server_id) {
                entry.clone_from(&server);
            }
        }
        tracing::debug!(
            "hydrated persisted DCR client onto config MCP server server_id={server_id}"
        );
    }
}

pub(super) fn used_prefixes(held: &ServerRegistry, server_id: &str) -> BTreeMap<String, String> {
    let mut used = BTreeMap::new();
    for server in held.config_servers.values().chain(held.db_servers.values()) {
        if server.fields.server_id == server_id {
            continue;
        }
        if let Some(prefix) = server
            .fields
            .short_prefix
            .as_ref()
            .filter(|prefix| !prefix.is_empty())
        {
            used.insert(prefix.clone(), server.fields.server_id.clone());
        }
    }
    used
}

// Another load can install the same free prefix between the first read and the registry write.
pub(super) fn reserve_prefix<D, F, S, R>(
    builder: &ServerBuilder<'_, D, F, S, R>,
    held: &ServerRegistry,
    server: &mut MCPServer,
) -> Result<(), BuildError> {
    let used = used_prefixes(held, &server.fields.server_id);
    let taken = server
        .fields
        .short_prefix
        .as_ref()
        .is_some_and(|prefix| used.contains_key(prefix));
    if taken {
        server.fields.short_prefix = None;
        builder.assign_unique_short_prefix(server, &used)?;
    }
    Ok(())
}

pub(super) async fn log_redacted_dump(registry: &SharedRegistry) {
    let dump = redacted_registry_dump(&registry.read().await.config_servers);
    let text = serde_json::to_string_pretty(&dump).unwrap_or_default();
    tracing::debug!("Loaded MCP Servers: {text}");
}

pub(super) async fn prime_discovery<F, C>(
    registry: &SharedRegistry,
    slots: &Arc<DiscoverySlots<F, C>>,
) where
    F: MetadataFetcher + 'static,
    C: Clock + 'static,
{
    let servers: Vec<MCPServer> = registry
        .read()
        .await
        .config_servers
        .values()
        .cloned()
        .collect();
    slots.prime(&servers);
}
