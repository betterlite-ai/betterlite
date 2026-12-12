use super::store::VaultStore;
use crate::db_settings_reload::ports::SecretManagerSelection;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_secret_managers::{
    secret_read_dispatch::{
        http_transport::{HttpExchange, TlsVerification},
        vault_http::VaultHttpTransport,
    },
    secret_types::KeyManagementSystem,
    vault::HashicorpSecretManager,
};
use betterlite_server_management::config_override_support::{
    audit::ConfigOverrideAudit,
    environment::{EnvironmentSnapshot, RuntimeEnvironment},
    state::{OverrideRuntimeState, SecretManagerControl, SecretManagerInitError},
};
use std::sync::{Arc, Mutex};

// Composition supplies the same selection used for secret reads and periodic reloads.
pub trait VaultControl: SecretManagerSelection {
    fn vault_client(&self) -> Option<Arc<HashicorpSecretManager<VaultHttpTransport>>>;
}

pub struct Runtime {
    pub environment: RuntimeEnvironment,
    pub marker: OverrideRuntimeState,
    pub control: Box<dyn VaultControl>,
}

#[derive(Clone)]
pub struct VaultState {
    pub database: Option<Arc<dyn VaultStore>>,
    pub cipher: Arc<DbCipher>,
    pub runtime: Arc<Mutex<Runtime>>,
    pub exchange: Arc<dyn HttpExchange>,
    pub tls: TlsVerification,
    pub audit: Arc<dyn ConfigOverrideAudit>,
}

pub(super) struct ControlBridge<'runtime> {
    pub control: &'runtime mut dyn VaultControl,
    pub environment: &'runtime EnvironmentSnapshot,
}
impl SecretManagerControl for ControlBridge<'_> {
    fn active_manager(&self) -> Option<KeyManagementSystem> {
        self.control.active_manager()
    }
    fn drop_active_manager(&mut self) {
        self.control.drop_active_manager();
    }
    fn initialize(&mut self, kind: KeyManagementSystem) -> Result<(), SecretManagerInitError> {
        self.control.initialize(kind, self.environment)
    }
}
