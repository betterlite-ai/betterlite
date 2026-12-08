pub mod body;
pub(crate) mod error;
pub(crate) mod management;
pub mod ports;
pub mod router;
pub mod types;

mod tests;

use std::sync::Arc;

use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_mcp::registry::resolution::{DbLookup, ServerAccessCheck};
use betterlite_mcp::registry::servers::SharedRegistry;

use crate::mcp::management_server_access::AccessibleServerSources;
use betterlite_server_guardrails::failure_hook::ports::Clock;

use self::ports::{
    ByokCredentialInvalidation, OAuthTokenCache, ServerBatchRead, UserCredentialStore,
};

// The ports the mount task fills: no route reads a global, and the store and the caches are only contracts here
pub struct UserCredentialRoutesState<Access, Sources>
where
    Access: ServerAccessCheck,
    Sources: AccessibleServerSources,
{
    pub database: Option<Arc<PostgresStore>>,
    pub store: Arc<dyn UserCredentialStore>,
    pub byok: Arc<dyn ByokCredentialInvalidation>,
    pub tokens: Arc<dyn OAuthTokenCache>,
    pub servers: Arc<dyn ServerBatchRead>,
    pub registry: SharedRegistry,
    pub db_lookup: Arc<dyn DbLookup>,
    pub access: Arc<Access>,
    pub sources: Arc<Sources>,
    pub clock: Arc<dyn Clock>,
}

impl<Access, Sources> Clone for UserCredentialRoutesState<Access, Sources>
where
    Access: ServerAccessCheck,
    Sources: AccessibleServerSources,
{
    fn clone(&self) -> Self {
        Self {
            database: self.database.clone(),
            store: Arc::clone(&self.store),
            byok: Arc::clone(&self.byok),
            tokens: Arc::clone(&self.tokens),
            servers: Arc::clone(&self.servers),
            registry: Arc::clone(&self.registry),
            db_lookup: Arc::clone(&self.db_lookup),
            access: Arc::clone(&self.access),
            sources: Arc::clone(&self.sources),
            clock: Arc::clone(&self.clock),
        }
    }
}
