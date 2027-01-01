use std::sync::{Arc, PoisonError};

use betterlite_config::types::Config;
use betterlite_db::db_lifecycle::DatabaseFailure as _;
use betterlite_secret_managers::secret_read_dispatch::protocols::ReaderFuture;
use betterlite_secret_managers::{
    secret_lookup::{SecretLookup, manager::ManagerState},
    secret_read_dispatch::{
        SecretManagerClient, protocols::ManagerSecretReader, settings::SecretManagerSettings,
    },
    secret_types::{KeyManagementSystem, SecretAccessMode},
};
use secrecy::SecretString;

use super::super::{environment_map, lifecycle_inputs, load_config, unreachable_pool};
use super::{unavailable_handle, writer_only};
use crate::startup_checks::database_steps::{
    lifecycle,
    settings::{self, StartupMasterKey},
};

#[tokio::test(start_paused = true)]
async fn lifecycle_startup_probe_is_skipped_only_when_disabled() {
    let config = load_config("", &[]);
    let handle = unavailable_handle();
    let mut disabled = lifecycle_inputs();
    disabled.health_check_disabled = vault_disables_probe(&config).await;
    let pool = unreachable_pool();
    let (disabled_lifecycle, skipped) = lifecycle::start(
        &config,
        disabled,
        &handle,
        None,
        writer_only(&pool, &handle),
    )
    .await;
    assert!(skipped.is_none());
    disabled_lifecycle.stop().await;

    let enabled = lifecycle_inputs();
    let (enabled_lifecycle, failure) =
        lifecycle::start(&config, enabled, &handle, None, writer_only(&pool, &handle)).await;
    let reported = failure.expect("the startup probe reports the unavailable database");
    assert!(reported.is_connection_failure());
    assert_eq!(
        reported.to_string(),
        "the database lifecycle operation failed"
    );
    enabled_lifecycle.stop().await;
}

async fn vault_disables_probe(config: &Config) -> bool {
    let lookup = SecretLookup::environment_only();
    *lookup
        .manager
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(ManagerState {
        client: SecretManagerClient::Vault(Arc::new(DisableProbe)),
        settings: Some(SecretManagerSettings::default()),
        system: Some(KeyManagementSystem::HashicorpVault),
        access_mode: SecretAccessMode::ReadOnly,
        hosted_keys: None,
        writer: None,
    }));
    settings::startup_secrets(
        config,
        &environment_map(&[]),
        &lookup,
        StartupMasterKey::Resolve,
    )
    .await
    .unwrap()
    .health_check_disabled
}

struct DisableProbe;

impl ManagerSecretReader for DisableProbe {
    fn read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
    ) -> ReaderFuture<'borrowed> {
        Box::pin(async move {
            if secret_name == "LITELLM_MASTER_KEY" {
                return None;
            }
            assert_eq!(secret_name, "DISABLE_PRISMA_HEALTH_CHECK_ON_STARTUP");
            Some(SecretString::from("true"))
        })
    }
}
