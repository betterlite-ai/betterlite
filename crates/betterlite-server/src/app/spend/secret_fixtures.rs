use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::settings::{DbRow, JsonValue};
use betterlite_config::spend_storage::ENV_STORE_PROMPTS;
use betterlite_secret_managers::secret_lookup::manager::ManagerState;
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_read_dispatch::protocols::SyncSecretReader;
use betterlite_secret_managers::secret_read_dispatch::settings::SecretManagerSettings;
use betterlite_secret_managers::secret_types::{KeyManagementSystem, SecretAccessMode};
use secrecy::SecretString;
use tokio::runtime::Handle;

use crate::state::shared::Shared;

pub(super) fn install_vault(shared: &Shared, reader: Arc<dyn SyncSecretReader>) {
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

impl SyncSecretReader for ColdVault {
    fn sync_read_secret(&self, secret_name: &str) -> Option<SecretString> {
        assert_eq!(secret_name, self.name);
        Handle::try_current().unwrap_err();
        self.value.map(SecretString::from)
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
        let (yaml, database) = match self {
            Self::Yaml if enabled => (Some("TRUE"), false),
            Self::Yaml => (Some(" true "), true),
            Self::Database => (None, enabled),
            Self::Environment | Self::Managed | Self::MissingSecret => {
                return self.change_secret(shared, enabled).await;
            }
        };
        let key = "store_prompts_in_spend_logs".to_owned();
        let mut live = shared.config_sync.live_config.lock().await;
        if let Some(text) = yaml {
            live.general_settings.load_yaml(BTreeMap::from([(
                key.clone(),
                JsonValue::String(text.to_owned()),
            )]));
        }
        live.general_settings.apply_db_row(
            DbRow::GeneralSettings,
            BTreeMap::from([(key, JsonValue::Bool(database))]),
        );
    }

    async fn change_secret(&self, shared: &Shared, enabled: bool) {
        let managed = matches!(self, Self::Managed);
        let fallback = if managed { !enabled } else { enabled };
        shared
            .live_secrets
            .environment
            .lock()
            .await
            .insert(ENV_STORE_PROMPTS.to_owned(), fallback.to_string());
        if !matches!(self, Self::Environment) {
            let text = if enabled { "true" } else { "false" };
            install_vault(
                shared,
                Arc::new(ColdVault {
                    name: ENV_STORE_PROMPTS,
                    value: managed.then_some(text),
                }),
            );
        }
    }
}
