#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use betterlite_config::sections::key_management_settings::Settings;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_types::KeyManagementSystem;
use betterlite_server_management::config_override_support::environment::EnvironmentSnapshot;
use betterlite_server_ops::db_settings_reload::ports::SecretManagerSelection as _;

use crate::db_object_sync::settings_reloads::secret_manager::SelectingSecretManager;

#[test]
fn direct_initialize_selects_the_vault_manager_without_preflight() {
    let lookup = SecretLookup::environment_only();
    let mirror = lookup.clone();
    let mut selection =
        SelectingSecretManager::new(Arc::clone(&lookup.manager), Settings::default(), None)
            .expect("the retirement worker starts");
    let vault = EnvironmentSnapshot {
        values: BTreeMap::from([
            (
                "HCP_VAULT_ADDR".to_owned(),
                "http://vault.test:8200".to_owned(),
            ),
            ("HCP_VAULT_TOKEN".to_owned(), "vault-token".to_owned()),
        ]),
    };
    selection
        .initialize(KeyManagementSystem::HashicorpVault, &vault)
        .expect("a direct initialize reserves its own retirement permit");
    assert_eq!(
        selection.active_manager(),
        Some(KeyManagementSystem::HashicorpVault)
    );
    let installed = mirror
        .manager
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let manager = installed
        .as_ref()
        .expect("the clone sees the Vault manager");
    assert_eq!(manager.system, Some(KeyManagementSystem::HashicorpVault));
}
