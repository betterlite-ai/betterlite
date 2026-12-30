use std::collections::BTreeMap;
use std::sync::Arc;

use super::super::dump::redacted_registry_dump;
use super::super::ports::DcrHydrator;
use crate::discovery_slots::DiscoverySlots;
use crate::discovery_slots::clock::Clock;
use crate::oauth_discovery::fetch::MetadataFetcher;
use crate::registry::servers::{ServerRegistry, SharedRegistry};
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
    for server in held.get_registry() {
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

pub(super) async fn log_redacted_dump(registry: &SharedRegistry) {
    let dump = redacted_registry_dump(&registry.read().await.config_servers);
    let text = serde_json::to_string_pretty(&dump).unwrap_or_default();
    tracing::debug!("Loaded MCP Servers: {text}");
}

// DCR hydration fills only the client credentials, so a hydrated record is still the one this load installed.
fn same_install(ours: &MCPServer, live: &MCPServer) -> bool {
    let mut restored = live.fields.clone();
    restored.client_id.clone_from(&ours.fields.client_id);
    restored
        .client_secret
        .clone_from(&ours.fields.client_secret);
    restored
        .token_endpoint_auth_method
        .clone_from(&ours.fields.token_endpoint_auth_method);
    restored == ours.fields
}

// A definition another load replaced, or one a database row shadows, leaves the live slot alone.
pub(super) async fn prime_discovery<F, C>(
    registry: &SharedRegistry,
    slots: &Arc<DiscoverySlots<F, C>>,
    installed: &[MCPServer],
) where
    F: MetadataFetcher + 'static,
    C: Clock + 'static,
{
    let held = registry.read().await;
    let mut live = Vec::new();
    for ours in installed {
        let server_id = &ours.fields.server_id;
        if let Some(current) = held.config_servers.get(server_id)
            && !held.db_servers.contains_key(server_id)
            && same_install(ours, current)
        {
            live.push(current.clone());
        }
    }
    slots.prime(&live);
    drop(held);
}
