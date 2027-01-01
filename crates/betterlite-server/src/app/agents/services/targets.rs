use std::sync::Arc;

use betterlite_auth::agent_access::reads::TargetAgents;
use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::agent_store::AgentIdentityStore;
use betterlite_auth::agent_store::agent;
use betterlite_auth::agent_store::cache::ManagementObjectCache;
use betterlite_auth::auth_cache::AuthCache;
use betterlite_auth::identity::AgentIdentityFailure;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;

use crate::state::shared::Shared;

// resolve_managed_agent: the store reads through user_api_key_cache, and without a database client there is none
#[must_use]
pub fn identity_store(shared: &Shared) -> Option<AgentIdentityStore> {
    let cache: Arc<dyn ManagementObjectCache> =
        Arc::<AuthCache<DualCache<LocalMemoryOps>>>::clone(&shared.auth_cache);
    shared
        .db
        .as_ref()
        .map(|database| AgentIdentityStore::from_client(database, Some(cache)))
}

// B4780's target agent reads over B4773's store
#[derive(Clone)]
pub struct StoreTargets {
    pub store: Option<AgentIdentityStore>,
}

impl TargetAgents for StoreTargets {
    fn has_database(&self) -> bool {
        self.store.is_some()
    }

    async fn agent(&self, agent_id: &str) -> Result<Option<AgentResponse>, AgentIdentityFailure> {
        let Some(store) = self.store.as_ref() else {
            // B4780 asks has_database first, so a missing store is never read
            return Ok(None);
        };
        agent::load(store, agent_id).await
    }
}
