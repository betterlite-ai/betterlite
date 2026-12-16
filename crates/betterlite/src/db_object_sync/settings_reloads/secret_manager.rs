use betterlite_config::sections::key_management_settings::Settings;
use betterlite_config::tls::VerifySetting;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_types::KeyManagementSystem;
use betterlite_server_management::config_override_support::environment::EnvironmentSnapshot;
use betterlite_server_management::config_override_support::state::SecretManagerInitError;
use betterlite_server_ops::db_settings_reload::ports::SecretManagerSelection;
use std::sync::{Arc, PoisonError, RwLock};

use crate::config_boot::secret_manager::select_secret_manager;

pub struct SelectingSecretManager {
    pub lookup: Arc<RwLock<SecretLookup>>,
    pub settings: Settings,
    pub ssl_verify: Option<VerifySetting>,
}

impl SecretManagerSelection for SelectingSecretManager {
    fn active_manager(&self) -> Option<KeyManagementSystem> {
        let lookup = self.lookup.read().unwrap_or_else(PoisonError::into_inner);
        lookup.manager.as_ref()?.system
    }

    fn drop_active_manager(&mut self) {
        self.lookup
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .manager = None;
    }

    fn initialize(
        &mut self,
        kind: KeyManagementSystem,
        environment: &EnvironmentSnapshot,
    ) -> Result<(), SecretManagerInitError> {
        let selected = select_secret_manager(
            Some(system_name(kind)),
            &self.settings,
            None,
            &environment.values,
            self.ssl_verify.as_ref(),
        );
        match selected {
            Ok(manager) => {
                self.lookup
                    .write()
                    .unwrap_or_else(PoisonError::into_inner)
                    .manager = Some(manager);
                Ok(())
            }
            Err(error) => Err(SecretManagerInitError {
                message: error.to_string(),
            }),
        }
    }
}

#[must_use]
pub(super) const fn system_name(system: KeyManagementSystem) -> &'static str {
    match system {
        KeyManagementSystem::AwsKms => "aws_kms",
        KeyManagementSystem::AwsSecretManager => "aws_secret_manager",
        KeyManagementSystem::GoogleSecretManager => "google_secret_manager",
        KeyManagementSystem::GoogleKms => "google_kms",
        KeyManagementSystem::HashicorpVault => "hashicorp_vault",
        KeyManagementSystem::Cyberark => "cyberark",
        KeyManagementSystem::AzureKeyVault => "azure_key_vault",
        KeyManagementSystem::Local => "local",
        KeyManagementSystem::Custom => "custom",
    }
}
