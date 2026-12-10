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
        match &*self
            .installed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
        {
            Installed::Ready(composed) => Some(Arc::clone(&composed.authenticator)),
            Installed::Failed | Installed::Unbuilt => None,
        }
    }

    // The shared writer the management routes evict through; the first caller builds the composition that installs it.
    #[must_use]
    pub(crate) fn invalidation(state: &Arc<ServerState>) -> Option<Arc<AuthInvalidation>> {
        let Some(composed) = Self::composed(state) else {
            return None;
        };
        let invalidation = Arc::clone(&composed.invalidation);
        Some(invalidation)
    }

    // The gateway cache inside that same composition, which the team and org lookups read through.
    #[must_use]
    pub(crate) fn gateway_cache(state: &Arc<ServerState>) -> Option<Arc<GatewayCache>> {
        let Some(composed) = Self::composed(state) else {
            return None;
        };
        let cache = Arc::clone(&composed.cache);
        Some(cache)
    }

    // Route builders mount synchronously, so this composes on the caller when nothing has yet; every later caller shares it.
    fn composed(state: &Arc<ServerState>) -> Option<Arc<Composed>> {
        let slot = &state.auth_key_lookup;
        let mut installed = slot
            .installed
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if matches!(&*installed, Installed::Unbuilt) {
            *installed = install_now(state, &slot.tasks);
        }
        match &*installed {
            Installed::Ready(composed) => Some(Arc::clone(composed)),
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
        let server = Arc::clone(state);
        let tasks = slot.tasks.clone();
        let built = slot
            .tasks
            .spawn_blocking(move || compose(&server, &tasks))
            .await;
        let outcome = match built {
            Ok(Ok(composed)) => Some(composed),
            Ok(Err(error)) => {
                tracing::error!(%error, "the database key authentication did not install");
                None
            }
            Err(error) => {
                tracing::error!(%error, "the database key authentication build did not finish");
                None
            }
        };
        let mut installed = slot
            .installed
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if matches!(&*installed, Installed::Unbuilt) {
            *installed = match outcome {
                Some(composed) => Installed::Ready(Arc::new(composed)),
                None => Installed::Failed,
            };
        }
        match &*installed {
            Installed::Ready(composed) => Some(Arc::clone(&composed.authenticator)),
            Installed::Failed | Installed::Unbuilt => None,
        }
    }
}

fn install_now(state: &Arc<ServerState>, tasks: &TaskTracker) -> Installed {
    match compose(state, tasks) {
        Ok(composed) => Installed::Ready(Arc::new(composed)),
        Err(error) => {
            tracing::error!(%error, "the database key authentication did not install");
            Installed::Failed
        }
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
        match self.invalidation.as_deref() {
            Some(invalidation) => invalidation.auth.delete_sync(key),
            None => Ok(()),
        }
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
