use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::master_database_auth::ports::{MasterKeyCacheSink, MasterKeyResolver};
use betterlite_config::types::Config;

use crate::state::shared::Shared;

// The master branch's collaborators: the configured JWT switch, and the store and cache the proxy installs once it owns them.
pub struct Slot {
    pub enable_jwt_auth: bool,
    resolver: Mutex<Option<Arc<dyn MasterKeyResolver>>>,
    cache: Mutex<Option<Arc<dyn MasterKeyCacheSink>>>,
}

impl Slot {
    #[must_use]
    pub fn new(config: &Config, _shared: &Shared) -> Self {
        Self {
            enable_jwt_auth: config.sections.auth_headers.enable_jwt_auth.0,
            resolver: Mutex::new(None),
            cache: Mutex::new(None),
        }
    }

    // B870 installs the identity store as the resolver and B734 installs the key cache as the sink; without them the master branch runs alone.
    pub fn install_resolver(&self, resolver: Arc<dyn MasterKeyResolver>) {
        *self.resolver.lock().unwrap_or_else(PoisonError::into_inner) = Some(resolver);
    }

    pub fn install_cache(&self, cache: Arc<dyn MasterKeyCacheSink>) {
        *self.cache.lock().unwrap_or_else(PoisonError::into_inner) = Some(cache);
    }

    #[must_use]
    pub fn resolver(&self) -> Option<Arc<dyn MasterKeyResolver>> {
        self.resolver
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    #[must_use]
    pub fn cache(&self) -> Option<Arc<dyn MasterKeyCacheSink>> {
        self.cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}
