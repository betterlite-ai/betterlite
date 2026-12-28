use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, RwLock};

use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_vertex::credential_sources::sdk::CredentialClock;
use betterlite_vertex::token_cache::CredentialCache;
use betterlite_vertex::token_cache::executor::CredentialExecutor;

use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_server_passthrough::pass_through_credentials::{
    PassthroughEndpointRouter, ProviderResolver,
};
use betterlite_server_passthrough::passthrough::route_registration::{
    PassThroughRoutes, SharedPassThroughRoutes,
};

pub mod mcp;
#[cfg(any(test, feature = "testing"))]
pub mod offline;
pub mod vectors;

mod tests;

pub struct PassThroughState {
    pub credentials: Arc<RwLock<PassthroughEndpointRouter>>,
    pub vertex_tokens: Arc<CredentialCache>,
    pub routes: SharedPassThroughRoutes,
}

impl PassThroughState {
    #[must_use]
    pub fn new(
        clock: Arc<dyn CredentialClock>,
        executor: Arc<dyn CredentialExecutor>,
        resolve_provider: ProviderResolver,
        credentials: CredentialSnapshot,
        secrets: LiveSecrets,
    ) -> Self {
        Self {
            credentials: Arc::new(RwLock::new(PassthroughEndpointRouter {
                deployments: Vec::new(),
                resolve_provider,
                credentials,
                secrets,
                vertex_by_deployment_key: BTreeMap::new(),
                default_vertex_config: None,
            })),
            vertex_tokens: Arc::new(CredentialCache::new(clock, executor)),
            routes: Arc::new(Mutex::new(PassThroughRoutes::default())),
        }
    }
}
