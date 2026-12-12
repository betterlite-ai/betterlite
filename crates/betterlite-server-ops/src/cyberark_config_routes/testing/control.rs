use std::sync::{Arc, Mutex, PoisonError};

use betterlite_secret_managers::{
    cyberark::CyberArkSecretManager, secret_read_dispatch::conjur_http::ConjurHttpTransport,
    secret_types::KeyManagementSystem,
};
use betterlite_server_management::config_override_support::{
    environment::EnvironmentSnapshot, state::SecretManagerInitError,
};
use tokio::time::Instant;

use super::super::state::CyberArkControl;
use super::Exchange;
use crate::db_settings_reload::ports::SecretManagerSelection;

pub(super) struct Control {
    pub(super) client: Option<Arc<CyberArkSecretManager<ConjurHttpTransport>>>,
    pub(super) exchange: Arc<Exchange>,
    pub(super) initializations: Arc<Mutex<Vec<EnvironmentSnapshot>>>,
    pub(super) active: Option<KeyManagementSystem>,
}

impl SecretManagerSelection for Control {
    fn active_manager(&self) -> Option<KeyManagementSystem> {
        self.active
    }
    fn drop_active_manager(&mut self) {
        self.client = None;
        self.active = None;
    }
    fn initialize(
        &mut self,
        kind: KeyManagementSystem,
        environment: &EnvironmentSnapshot,
    ) -> Result<(), SecretManagerInitError> {
        self.initializations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(environment.clone());
        if kind == KeyManagementSystem::HashicorpVault {
            self.active = Some(kind);
            return Ok(());
        }
        let client = CyberArkSecretManager::new(
            &environment.values,
            ConjurHttpTransport {
                exchange: Arc::<Exchange>::clone(&self.exchange),
            },
            Arc::new(Instant::now),
        )
        .map_err(|_error| SecretManagerInitError {
            message: "sensitive initialization detail".to_owned(),
        })?;
        self.client = Some(Arc::new(client));
        self.active = Some(kind);
        Ok(())
    }
}

impl CyberArkControl for Control {
    fn cyberark_client(&self) -> Option<Arc<CyberArkSecretManager<ConjurHttpTransport>>> {
        self.client.as_ref().map(Arc::clone)
    }
}
