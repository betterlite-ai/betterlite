use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock, RwLockWriteGuard};

use betterlite_auth::auth_admission::ports::{DestinationSeedError, TenantDestinations};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::types::Config;
use betterlite_core::api::request_setup_options::{
    CallbackVarsDecryption, RandomSessionIds, RequestSetupOptions,
};
use betterlite_logging::otel::logger_runtime::LoggerRuntime;
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;
use indexmap::IndexMap;

use super::setup_settings;
use crate::app::callbacks::tenant_destinations::TenantDestinationAdapter;
use crate::state::shared::Shared;

type Adapter<D> = TenantDestinationAdapter<RandomSessionIds, D, BTreeMap<String, String>>;

// Auth seeds destinations before request intake. Keep its own decryption port and the published runtime.
pub struct LiveTenantDestinations<D> {
    adapter: RwLock<Adapter<D>>,
    overrides: Arc<RuntimeOverrides>,
}

impl<D> LiveTenantDestinations<D> {
    #[must_use]
    pub fn new(
        config: &Config,
        shared: &Shared,
        runtime: Arc<LoggerRuntime>,
        decryption: D,
    ) -> Self {
        let setup = RequestSetupOptions {
            settings: setup_settings(config, shared),
            session_ids: RandomSessionIds,
            decryption,
            environment: shared.environment.clone(),
        };
        Self {
            adapter: RwLock::new(TenantDestinationAdapter { setup, runtime }),
            overrides: Arc::clone(&shared.config_sync.runtime_overrides),
        }
    }
}

impl<D: CallbackVarsDecryption + Send + Sync> TenantDestinations for LiveTenantDestinations<D> {
    fn seed(
        &self,
        auth: &UserAPIKeyAuth,
        headers: &IndexMap<String, String>,
    ) -> Result<(), DestinationSeedError> {
        let adapter = self.adapter.read().unwrap_or_else(PoisonError::into_inner);
        if self
            .overrides
            .provider_url_allowed_hosts()
            .is_none_or(|hosts| hosts == adapter.setup.settings.allowed_hosts)
        {
            return adapter.seed(auth, headers);
        }
        drop(adapter);
        // A second update may have arrived while waiting for concurrent seeds to finish.
        let mut updated = self.adapter.write().unwrap_or_else(PoisonError::into_inner);
        if let Some(latest) = self.overrides.provider_url_allowed_hosts() {
            updated.setup.settings.allowed_hosts = latest;
        }
        RwLockWriteGuard::downgrade(updated).seed(auth, headers)
    }
}
