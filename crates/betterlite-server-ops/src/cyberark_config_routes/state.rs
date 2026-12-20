use super::store::CyberArkStore;
use crate::db_settings_reload::ports::SecretManagerSelection;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_secret_managers::{
    cyberark::CyberArkSecretManager,
    secret_read_dispatch::{conjur_http::ConjurHttpTransport, http_transport::HttpExchange},
};
use betterlite_server_management::config_override_support::{
    audit::ConfigOverrideAudit, environment::RuntimeEnvironment, state::OverrideRuntimeState,
};
use std::sync::{Arc, Mutex};

// Composition shares this selection with the secret readers and configuration reload.
pub trait CyberArkControl: SecretManagerSelection {
    fn cyberark_client(&self) -> Option<Arc<CyberArkSecretManager<ConjurHttpTransport>>>;
}
pub struct Runtime {
    pub environment: RuntimeEnvironment,
    pub marker: OverrideRuntimeState,
    pub control: Box<dyn CyberArkControl>,
}
#[derive(Clone)]
pub struct CyberArkState {
    pub database: Option<Arc<dyn CyberArkStore>>,
    pub cipher: Arc<DbCipher>,
    pub runtime: Arc<Mutex<Runtime>>,
    pub exchange: Arc<dyn HttpExchange>,
    pub audit: Arc<dyn ConfigOverrideAudit>,
}
