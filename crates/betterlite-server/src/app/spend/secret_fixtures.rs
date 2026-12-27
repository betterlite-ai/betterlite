use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::settings::{DbRow, JsonValue};
use betterlite_config::spend_storage::ENV_STORE_PROMPTS;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_secret_managers::secret_lookup::manager::ManagerState;
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_read_dispatch::protocols::SyncSecretReader;
use betterlite_secret_managers::secret_read_dispatch::settings::SecretManagerSettings;
use betterlite_secret_managers::secret_types::{KeyManagementSystem, SecretAccessMode};
use secrecy::SecretString;
use tokio::runtime::Handle;
use tokio::sync::{Notify, mpsc, oneshot};

use crate::spend::callbacks::ports::EventPolicy;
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
    fn sync_read_secret(&self, name: &str) -> Option<SecretString> {
        assert_eq!(name, self.name);
        Handle::try_current().unwrap_err();
        self.value.map(SecretString::from)
    }
}

pub(super) struct WaitingVault {
    name: &'static str,
    pub(super) started: Notify,
    release: Mutex<Option<oneshot::Receiver<()>>>,
}

impl SyncSecretReader for WaitingVault {
    fn sync_read_secret(&self, name: &str) -> Option<SecretString> {
        assert_eq!(name, self.name);
        self.started.notify_one();
        let mut gate = self.release.lock().unwrap();
        if let Some(receiver) = gate.take() {
            let _released = receiver.blocking_recv();
        }
        drop(gate);
        Some(SecretString::from("true"))
    }
}

pub(super) fn waiting_vault(
    shared: &Shared,
    name: &'static str,
) -> (Arc<WaitingVault>, oneshot::Sender<()>) {
    let (release, receiver) = oneshot::channel();
    let reader = Arc::new(WaitingVault {
        name,
        started: Notify::new(),
        release: Mutex::new(Some(receiver)),
    });
    install_vault(shared, Arc::<WaitingVault>::clone(&reader));
    (reader, release)
}

pub(super) struct PolicyProbe {
    pub(super) policy: Arc<dyn EventPolicy>,
    pub(super) observed: mpsc::Sender<bool>,
}

#[async_trait]
impl CallbackLogger for PolicyProbe {
    fn callback_name(&self) -> &'static str {
        "spend_policy_probe"
    }

    async fn async_log_success_event(&self, _event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        let (policy, _) = self.policy.snapshot().await;
        self.observed.try_send(policy.store_bodies).unwrap();
        Ok(())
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
                let mut live = shared.config_sync.live_config.lock().await;
                let database = if matches!(self, Self::Yaml) {
                    let text = if enabled { "TRUE" } else { " true " };
                    live.general_settings.load_yaml(BTreeMap::from([(
                        key.clone(),
                        JsonValue::String(text.to_owned()),
                    )]));
                    !enabled
                } else {
                    enabled
                };
                live.general_settings.apply_db_row(
                    DbRow::GeneralSettings,
                    BTreeMap::from([(key, JsonValue::Bool(database))]),
                );
            }
            Self::Environment | Self::Managed | Self::MissingSecret => {
                self.change_secret(shared, enabled).await;
            }
        }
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
