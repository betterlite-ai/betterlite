use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_identity::errors::AuthError;
use betterlite_auth::auth_key_lookup::key_identity;
use betterlite_auth::identity_store::IdentityStore;
use betterlite_server_mcp::lens_access::state::{Clock, IdSource, ModelNames};
use betterlite_server_mcp::lens_billing::key_validation::{KeyResolver, LensKey};
use chrono::{DateTime, Utc};
use rand::Rng as _;
use rand::rngs::StdRng;
use uuid::Uuid;

use crate::proxy_router::handle::RouterHandle;
use crate::state::ServerState;
use crate::state::auth_key_lookup::Slot as AuthKeyLookupSlot;

// validate_model reads llm_router per request, since the database sync can install the router after the mount
pub(crate) struct RouterModelNames {
    pub(crate) handle: Arc<RouterHandle>,
}

impl ModelNames for RouterModelNames {
    fn get_model_names(&self, team_id: Option<&str>) -> Vec<String> {
        let Some(router) = self.handle.get() else {
            return Vec::new();
        };
        let snapshot = router.catalog_snapshot();
        let listed = router
            .catalog_queries(&snapshot)
            .lookup
            .get_model_names(team_id);
        listed.unwrap_or_else(|error| {
            tracing::warn!(%error, "Lens could not list the router's model names");
            Vec::new()
        })
    }
}

// billing.py's validate_key: the IdentityStore the key lookup slot installs over the database and the key cache
pub(crate) struct IdentityKeys {
    pub(crate) server: Arc<ServerState>,
}

#[async_trait]
impl KeyResolver for IdentityKeys {
    async fn resolve(&self, hashed_token: &str) -> Result<LensKey, AuthError> {
        let _installed = AuthKeyLookupSlot::install(&self.server).await;
        let store = self
            .server
            .identity_store
            .store()
            .ok_or(AuthError::NoDatabaseConnection)?;
        let principal = store.resolve(hashed_token).await?;
        let key = IdentityStore::key_from_principal(&principal)?;
        let identity = key_identity(&key);
        Ok(LensKey {
            blocked: identity.blocked,
            is_session_token: identity.is_session_token,
            team_id: identity.team_id,
        })
    }
}

pub(crate) struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

// one generator the operating system seeded at the mount, shared by every worker registration
pub(crate) struct RandomIds {
    pub(crate) generator: Mutex<StdRng>,
}

impl IdSource for RandomIds {
    fn new_id(&self) -> String {
        Uuid::new_v4().to_string()
    }

    fn random_bytes(&self, count: usize) -> Vec<u8> {
        let mut bytes = vec![0_u8; count];
        self.generator
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .fill_bytes(&mut bytes);
        bytes
    }
}
