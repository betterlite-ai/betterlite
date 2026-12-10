use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_key_lookup::error::KeyLookupError;
use betterlite_auth::auth_key_lookup::{KeyAuthenticator, KeyLookupOutcome};
use betterlite_config::types::Config;
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::task::TaskTracker;

use self::compose::{Composed, compose};
use crate::management_effects::eviction::ManagementCacheEviction;
use crate::state::ServerState;
use crate::state::central_auth_checks::build::GatewayCache;
use crate::state::shared::Shared;

mod compose;
mod error;
mod failure_hook;
mod master_sink;
pub(crate) mod tests;

// The composed key reader, cache and permission stores, built once from the proxy's own database.
pub struct Slot {
    pub(crate) tasks: TaskTracker,
    installed: Mutex<Installed>,
    building: AsyncMutex<()>,
}

enum Installed {
    Unbuilt,
    Failed,
    Ready(Arc<Composed>),
}

impl Slot {
    #[must_use]
    pub fn new(_config: &Config, _shared: &Shared) -> Self {
        Self {
            tasks: TaskTracker::new(),
            installed: Mutex::new(Installed::Unbuilt),
            building: AsyncMutex::new(()),
        }
    }

    #[must_use]
    pub fn authenticator(&self) -> Option<Arc<dyn KeyAuthenticator>> {
        let Some(ready) = Self::composed(self) else {
            return None;
        };
        Some(Arc::clone(&ready.authenticator))
    }

    // The shared writer the management routes evict through; None until the server installs the one composition.
    #[must_use]
    pub(crate) fn invalidation(state: &Arc<ServerState>) -> Option<Arc<AuthInvalidation>> {
        let Some(ready) = Self::composed(&state.auth_key_lookup) else {
            return None;
        };
        Some(Arc::clone(&ready.invalidation))
    }

    // The gateway cache inside that same composition, which the team and org lookups read through.
    #[must_use]
    pub(crate) fn gateway_cache(state: &Arc<ServerState>) -> Option<Arc<GatewayCache>> {
        let Some(ready) = Self::composed(&state.auth_key_lookup) else {
            return None;
        };
        Some(Arc::clone(&ready.cache))
    }

    // Reads what the one installation stored; an accessor never builds a composition of its own.
    fn composed(slot: &Self) -> Option<Arc<Composed>> {
        let installed = slot
            .installed
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match &*installed {
            Installed::Ready(ready) => Some(Arc::clone(ready)),
            Installed::Failed | Installed::Unbuilt => None,
        }
    }

    // The first caller builds off the async thread, since opening the store's pool blocks; every later caller shares it.
    pub(crate) async fn install(state: &Arc<ServerState>) -> Option<Arc<dyn KeyAuthenticator>> {
        let slot = &state.auth_key_lookup;
        let _building = slot.building.lock().await;
        {
            let installed = slot
                .installed
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            match &*installed {
                Installed::Ready(composed) => return Some(Arc::clone(&composed.authenticator)),
                Installed::Failed => return None,
                Installed::Unbuilt => {}
            }
        }
        let outcome = Self::build_composition(slot, state).await;
        Self::record_outcome(slot, outcome);
        slot.authenticator()
    }

    async fn build_composition(slot: &Self, state: &Arc<ServerState>) -> Option<Arc<Composed>> {
        let server = Arc::clone(state);
        let tasks = slot.tasks.clone();
        let built = slot
            .tasks
            .spawn_blocking(move || compose(&server, &tasks))
            .await;
        match built {
            Ok(Ok(composed)) => Some(Arc::new(composed)),
            Ok(Err(error)) => {
                tracing::error!(%error, "the database key authentication did not install");
                None
            }
            Err(error) => {
                tracing::error!(%error, "the database key authentication build did not finish");
                None
            }
        }
    }

    fn record_outcome(slot: &Self, outcome: Option<Arc<Composed>>) {
        let installed = outcome.map_or_else(|| Installed::Failed, Installed::Ready);
        *slot
            .installed
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = installed;
    }
}

// A management route's synchronous delete over the slot's cache; before a composition exists there is no cache to evict.
pub(crate) struct SharedCacheEviction {
    pub(crate) invalidation: Option<Arc<AuthInvalidation>>,
}

impl ManagementCacheEviction for SharedCacheEviction {
    type Error = InvalidationError;

    #[cfg_attr(test, mutants::skip)]
    fn delete_cache(&self, key: &str) -> Result<(), InvalidationError> {
        self.invalidation
            .as_deref()
            .map_or_else(|| Ok(()), |invalidation| invalidation.auth.delete_sync(key))
    }
}

// The BYOK consent route's port: it builds the composition on first use and fails closed when nothing can be installed.
pub(crate) struct InstalledKeys {
    pub(crate) state: Arc<ServerState>,
}

#[async_trait]
impl KeyAuthenticator for InstalledKeys {
    async fn authenticate(&self, presented: &str) -> Result<KeyLookupOutcome, KeyLookupError> {
        let Some(authenticator) = Slot::install(&self.state).await else {
            return Err(KeyLookupError::NoDatabase);
        };
        authenticator.authenticate(presented).await
    }
}
