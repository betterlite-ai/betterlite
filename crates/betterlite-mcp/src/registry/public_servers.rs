use crate::registry::servers::ServerRegistry;
use crate::server_record::MCPServer;

pub trait PublicServers {
    #[must_use]
    fn is_server_public(&self, server_id: &str, public_ids: Option<&[String]>) -> bool;

    #[must_use]
    fn public_servers(&self) -> Vec<&MCPServer>;

    #[must_use]
    fn public_servers_among(&self, public_ids: &[String]) -> Vec<&MCPServer>;
}

impl PublicServers for ServerRegistry {
    fn is_server_public(&self, server_id: &str, public_ids: Option<&[String]>) -> bool {
        let Some(record) = self
            .db_servers
            .get(server_id)
            .or_else(|| self.config_servers.get(server_id))
        else {
            return false;
        };
        let listed = public_ids.map_or_else(
            || {
                self.public
                    .current()
                    .iter()
                    .any(|id| id.as_str() == server_id)
            },
            |published_ids| published_ids.iter().any(|id| id.as_str() == server_id),
        );
        listed || (!self.settings.public_hub_strict && record.fields.available_on_public_internet)
    }

    fn public_servers(&self) -> Vec<&MCPServer> {
        self.public_servers_among(&self.public.current())
    }

    fn public_servers_among(&self, public_ids: &[String]) -> Vec<&MCPServer> {
        self.get_registry()
            .into_iter()
            .filter(|server| self.is_server_public(&server.fields.server_id, Some(public_ids)))
            .collect()
    }
}

mod tests;
