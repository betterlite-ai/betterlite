use std::sync::{Arc, Mutex, PoisonError};

use crate::state::central_auth_checks::build::GatewayCache;
use async_trait::async_trait;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_key_lookup::error::KeyLookupError;
use betterlite_auth::auth_key_lookup::{KeyAuthenticator, KeyLookupOutcome};
use betterlite_config::types::Config;
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::task::TaskTracker;

use self::compose::compose;
use crate::state::ServerState;
use crate::state::shared::Shared;

mod compose;
mod error;
mod failure_hook;
mod master_sink;
mod tests;

// The composed key reader, cache and permission stores, built once from the proxy's own database.
pub struct Slot {
    pub(crate) tasks: TaskTracker,
    installed: Mutex<Installed>,
    building: AsyncMutex<()>,
}

enum Installed {
    Unbuilt,
    Failed,
    Ready(Arc<KeyRuntime>),
}

pub struct KeyRuntime {
    pub authenticator: Arc<dyn KeyAuthenticator>,
    pub cache: Arc<GatewayCache>,
    pub invalidation: Arc<AuthInvalidation>,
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
            Installed::Ready(runtime) => Some(Arc::clone(&runtime.authenticator)),
            Installed::Failed | Installed::Unbuilt => None,
        }
    }

    pub fn runtime(&self) -> Option<Arc<KeyRuntime>> {
        match &*self
            .installed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
        {
            Installed::Ready(runtime) => Some(Arc::clone(runtime)),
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
                Installed::Ready(runtime) => return Some(Arc::clone(&runtime.authenticator)),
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
            Ok(Ok(authenticator)) => Some(authenticator),
            Ok(Err(error)) => {
                tracing::error!(%error, "the database key authentication did not install");
                None
            }
            Err(error) => {
                tracing::error!(%error, "the database key authentication build did not finish");
                None
            }
        };
        *slot
            .installed
            .lock()
            .unwrap_or_else(PoisonError::into_inner) =
            outcome.map_or(Installed::Failed, Installed::Ready);
        slot.authenticator()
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
