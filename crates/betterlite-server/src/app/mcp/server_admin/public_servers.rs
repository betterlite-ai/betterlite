mod tests;

use async_trait::async_trait;
use betterlite_mcp::registry::public_list::PublicMcpServers as _;
use betterlite_mcp::registry::servers::SharedRegistry;
use betterlite_server_mcp::mcp::server_admin::ports::PublicServerSetting;

// litellm.public_mcp_servers is the live registry's list here, so make_public changes what the next public read sees
pub struct RegistryPublicServers {
    pub registry: SharedRegistry,
}

#[async_trait]
impl PublicServerSetting for RegistryPublicServers {
    async fn get(&self) -> Vec<String> {
        self.registry.read().await.public_mcp_servers().to_vec()
    }

    async fn set(&self, ids: Vec<String>) {
        self.registry.write().await.set_public_mcp_servers(ids);
    }
}
