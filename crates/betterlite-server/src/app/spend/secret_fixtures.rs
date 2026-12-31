use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::settings::{DbRow, JsonValue};
use betterlite_config::spend_storage::ENV_STORE_PROMPTS;
use betterlite_secret_managers::secret_lookup::manager::ManagerState;
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_read_dispatch::protocols::ManagerSecretReader;
use betterlite_secret_managers::secret_read_dispatch::protocols::ReaderFuture;
use betterlite_secret_managers::secret_read_dispatch::settings::SecretManagerSettings;
use betterlite_secret_managers::secret_types::{KeyManagementSystem, SecretAccessMode};
use secrecy::SecretString;

use crate::state::shared::Shared;

pub(super) fn install_vault(shared: &Shared, reader: Arc<dyn ManagerSecretReader>) {
    let manager = ManagerState {
        client: SecretManagerClient::Vault(reader),
        settings: Some(SecretManagerSettings::default()),
        system: Some(KeyManagementSystem::HashicorpVault),
        access_mode: SecretAccessMode::ReadOnly,
        hosted_keys: None,
        writer: None,
    };
    *shared.live_secrets.lookup.manager.write().unwrap() = Some(Arc::new(manager));
}

pub(super) struct ColdVault {
    pub name: &'static str,
    pub value: Option<&'static str>,
}

impl ManagerSecretReader for ColdVault {
    fn read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
    ) -> ReaderFuture<'borrowed> {
        Box::pin(async move {
            assert_eq!(secret_name, self.name);
            self.value.map(SecretString::from)
        })
    }
}

pub(crate) enum PromptSource {
    Environment,
    Database,
    Managed,
    MissingSecret,
    Yaml,
}

impl PromptSource {
    pub(crate) async fn change(&self, shared: &Shared, enabled: bool) {
        match self {
            Self::Database | Self::Yaml => {
                let key = "store_prompts_in_spend_logs".to_owned();
                let text = if enabled { "TRUE" } else { " true " };
                let mut live = shared.config_sync.live_config.lock().await;
                let settings = &mut live.general_settings;
                let database = if matches!(self, Self::Yaml) {
                    let value = JsonValue::String(text.to_owned());
                    settings.load_yaml(BTreeMap::from([(key.clone(), value)]));
                    !enabled
                } else {
                    enabled
                };
                let row = BTreeMap::from([(key, JsonValue::Bool(database))]);
                settings.apply_db_row(DbRow::GeneralSettings, row);
            }
            Self::Environment | Self::Managed | Self::MissingSecret => {
                let managed = matches!(self, Self::Managed);
                let fallback = if managed { !enabled } else { enabled };
                let environment = &shared.live_secrets.environment;
                environment
                    .lock()
                    .await
                    .insert(ENV_STORE_PROMPTS.to_owned(), fallback.to_string());
                let text = if enabled { "true" } else { "false" };
                if !matches!(self, Self::Environment) {
                    let reader = ColdVault {
                        name: ENV_STORE_PROMPTS,
                        value: managed.then_some(text),
                    };
                    install_vault(shared, Arc::new(reader));
                }
            }
        }
    }
}
