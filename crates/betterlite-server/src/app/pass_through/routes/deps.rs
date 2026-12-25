pub mod error;
pub mod failure;
pub mod handler;
pub mod logging;
pub mod pool;
pub mod runtime;

use std::sync::{Arc, PoisonError};

use crate::pass_through_credentials::shared::SharedEndpointRouter;
use crate::state::ServerState;

// B3602's router is one per process: every family reads the lock B10377 keeps in Shared, with the router's own live secrets
#[must_use]
pub fn shared_credentials(state: &ServerState) -> Arc<SharedEndpointRouter> {
    let router = Arc::clone(&state.shared.config_sync.pass_through.credentials);
    let secrets = router
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .secrets
        .clone();
    Arc::new(SharedEndpointRouter { router, secrets })
}
