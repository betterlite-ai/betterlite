use super::cleanup::ConfigOrigin;
use super::ports::LiveHydration;
use crate::config_loader::ports::DcrHydrator;
use crate::registry::servers::SharedRegistry;
use crate::server_record::{MCPServer, ServerFields};

// LiteLLM's _hydrate_config_servers_dcr_clients: best effort, never fails the reload
pub(super) async fn hydrate_config_servers<H>(registry: &SharedRegistry, dcr: &H)
where
    H: DcrHydrator,
{
    let config_servers: Vec<MCPServer> = {
        let held = registry.read().await;
        held.config_servers.values().cloned().collect()
    };
    for server in config_servers {
        merge_stored_client(registry, dcr, server).await;
    }
}

impl<H> DcrHydrator for LiveHydration<'_, H>
where
    H: DcrHydrator,
{
    // The stored client is merged into the live entry, so the caller never writes its clone back.
    async fn hydrate(&self, server: &mut MCPServer) -> bool {
        merge_stored_client(&self.registry, self.inner, server.clone()).await;
        false
    }
}

async fn merge_stored_client<H>(registry: &SharedRegistry, dcr: &H, original: MCPServer)
where
    H: DcrHydrator,
{
    let mut server = original.clone();
    if !dcr.hydrate(&mut server).await {
        return;
    }
    let server_id = &original.fields.server_id;
    let registration =
        |fields: &ServerFields| ConfigOrigin::from_fields(fields, fields.alias.as_deref());
    let mut held = registry.write().await;
    let Some(entry) = held.config_servers.get_mut(server_id) else {
        return;
    };
    let explicit = entry
        .fields
        .client_id
        .as_deref()
        .is_some_and(|client_id| !client_id.is_empty());
    // A newer definition or an explicit client_id took the entry while the store was read.
    if explicit || registration(&entry.fields) != registration(&original.fields) {
        return;
    }
    entry.fields.client_id = server.fields.client_id;
    entry.fields.client_secret = server.fields.client_secret;
    entry.fields.token_endpoint_auth_method = server.fields.token_endpoint_auth_method;
    drop(held);
    tracing::debug!("hydrated persisted DCR client onto config MCP server server_id={server_id}");
}
