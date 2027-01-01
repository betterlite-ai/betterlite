use std::sync::{PoisonError, RwLock};

use crate::registry::servers::ServerRegistry;

// litellm.public_mcp_servers: each reader asks it per call, so a stored row or make_public shows on the next one
pub trait PublicServersSource: Send + Sync {
    #[must_use]
    fn current(&self) -> Vec<String>;

    fn set(&self, ids: Vec<String>);
}

// The list a registry holds when no override store backs it
#[derive(Debug, Default)]
pub struct HeldPublicServers {
    pub ids: RwLock<Vec<String>>,
}

impl PublicServersSource for HeldPublicServers {
    fn current(&self) -> Vec<String> {
        self.ids
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn set(&self, ids: Vec<String>) {
        *self.ids.write().unwrap_or_else(PoisonError::into_inner) = ids;
    }
}

pub trait PublicMcpServers {
    #[must_use]
    fn public_mcp_servers(&self) -> Vec<String>;

    fn set_public_mcp_servers(&mut self, ids: Vec<String>);
}

impl PublicMcpServers for ServerRegistry {
    fn public_mcp_servers(&self) -> Vec<String> {
        self.public.current()
    }

    fn set_public_mcp_servers(&mut self, ids: Vec<String>) {
        self.public.set(ids);
    }
}

mod tests;
