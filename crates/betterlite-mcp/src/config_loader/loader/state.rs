use std::collections::BTreeMap;

use super::super::dump::redacted_registry_dump;
use super::super::ports::DcrHydrator;
use crate::registry::servers::{ServerRegistry, SharedRegistry};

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
        let Some(original) = stored else {
            continue;
        };
        let mut server = original.clone();
        if !dcr.hydrate(&mut server).await {
            continue;
        }
        let mut table = registry.write().await;
        // A replacement may have installed while the persisted client lookup was in flight.
        let Some(entry) = table.config_servers.get_mut(&server_id) else {
            continue;
        };
        if *entry != original {
            continue;
        }
        *entry = server;
        drop(table);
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
