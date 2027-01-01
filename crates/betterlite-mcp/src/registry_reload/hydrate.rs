use std::sync::Arc;

use super::ports::{LiveHydration, ToolRegistrySink};
use crate::config_loader::ports::DcrHydrator;
use crate::registry::servers::SharedRegistry;
use crate::server_record::MCPServer;

// LiteLLM's _hydrate_config_servers_dcr_clients: best effort, never fails the reload
pub(super) async fn hydrate_config_servers<H, T>(
    registry: &SharedRegistry,
    dcr: &H,
    generations: &T,
) where
    H: DcrHydrator,
    T: ToolRegistrySink,
{
    let server_ids: Vec<String> = registry
        .read()
        .await
        .config_servers
        .keys()
        .cloned()
        .collect();
    for server_id in server_ids {
        merge_stored_client(registry, dcr, generations, &server_id).await;
    }
}

impl<H, T> DcrHydrator for LiveHydration<'_, H, T>
where
    H: DcrHydrator,
    T: ToolRegistrySink,
{
    // The stored client is merged into the live entry, so the caller never writes its clone back.
    async fn hydrate(&self, server: &mut MCPServer) -> bool {
        let server_id = &server.fields.server_id;
        merge_stored_client(&self.registry, self.inner, self.generations, server_id).await;
        false
    }
}

async fn merge_stored_client<H, T>(
    registry: &SharedRegistry,
    dcr: &H,
    generations: &T,
    server_id: &str,
) where
    H: DcrHydrator,
    T: ToolRegistrySink,
{
    // A config load installs and starts a generation under one write guard, so this read sees both together.
    let snapshot = registry.read().await;
    let Some(mut server) = snapshot.config_servers.get(server_id).cloned() else {
        return;
    };
    let started = generations.config_generation(server_id);
    drop(snapshot);
    if !dcr.hydrate(&mut server).await {
        return;
    }
    let mut held = registry.write().await;
    let current = generations.config_generation(server_id);
    let Some(entry) = held.config_servers.get_mut(server_id) else {
        return;
    };
    let explicit = entry
        .fields
        .client_id
        .as_deref()
        .is_some_and(|client_id| !client_id.is_empty());
    // An install, even of an identical definition, or another lookup took the entry while the store was read.
    if explicit || current.as_ref().map(Arc::as_ptr) != started.as_ref().map(Arc::as_ptr) {
        return;
    }
    entry.fields.client_id = server.fields.client_id;
    entry.fields.client_secret = server.fields.client_secret;
    entry.fields.token_endpoint_auth_method = server.fields.token_endpoint_auth_method;
    drop(held);
    tracing::debug!("hydrated persisted DCR client onto config MCP server server_id={server_id}");
}
