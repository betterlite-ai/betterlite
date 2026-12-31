mod tests;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, PoisonError};

use betterlite_config::loader::ConfigError;
use betterlite_config::sections::Section as _;
use betterlite_config::sections::key_management_settings::{self, Settings as KeySettings};
use betterlite_config::sections::secret_manager_bootstrap::Settings as BootstrapSettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::tls::VerifySetting;
use betterlite_secret_managers::secret_lookup::SecretValue;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::manager::{ManagerState, SharedManager};
use betterlite_secret_managers::secret_lookup::{ManagerSource, SecretLookup, SecretRequest};
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_types::KeyManagementSystem;
use betterlite_server_management::python_hooks::PythonHooks;
use secrecy::ExposeSecret as _;
use thiserror::Error;
use tokio::task::{JoinError, JoinSet};

use super::error::ConfigBootError;
use super::secret_manager::custom::ConfigFile;
use super::secret_manager::select_secret_manager;

const ENVIRONMENT_PREFIX: &str = "os.environ/";

#[derive(Debug, Error)]
pub enum RawSecretManagerError {
    #[error("could not decode the key management settings mapping")]
    SettingsValue {
        #[from]
        source: serde_json::Error,
    },
    #[error("could not resolve the key management settings")]
    Settings {
        #[from]
        source: ConfigError,
    },
    #[error("could not resolve the key management system reference")]
    System {
        #[from]
        source: SecretLookupError,
    },
    #[error("could not select the secret manager")]
    Selection {
        #[from]
        source: ConfigBootError,
    },
    #[error("the secret manager selection task failed")]
    SelectionTask {
        #[from]
        source: JoinError,
    },
    #[error("the secret manager selection task did not start")]
    SelectionMissing,
}

pub struct RawSecretManager {
    pub lookup: SecretLookup,
    pub settings: Option<KeySettings>,
    pub python_hooks: Arc<PythonHooks>,
}

impl RawSecretManager {
    #[must_use]
    pub const fn new(lookup: SecretLookup, python_hooks: Arc<PythonHooks>) -> Self {
        Self {
            lookup,
            settings: None,
            python_hooks,
        }
    }

    pub async fn initialize(
        &mut self,
        projection: &BootstrapSettings,
        config_file_path: Option<&Path>,
        env: &BTreeMap<String, String>,
        litellm_ssl_verify: Option<&VerifySetting>,
    ) -> Result<(), RawSecretManagerError> {
        let cell = &self.lookup.manager;
        let initial = cell.read().unwrap_or_else(PoisonError::into_inner).clone();
        if Self::has_client(initial.as_deref()) {
            return Ok(());
        }
        let Some(raw_system) = projection.key_management_system.as_deref() else {
            return Ok(());
        };
        let Some(system) = self
            .resolve_system(raw_system, env, initial.as_deref())
            .await?
        else {
            return Ok(());
        };
        if let Some(settings) = projection
            .key_management_settings
            .as_ref()
            .filter(|value| value.is_object())
        {
            self.settings = Some(resolved_settings(settings, &system, env)?);
        }
        let state = self
            .select(system, config_file_path, env, litellm_ssl_verify)
            .await?;
        Self::install_if_uninitialized(cell, state);
        Ok(())
    }

    async fn select(
        &self,
        system: String,
        config_file_path: Option<&Path>,
        env: &BTreeMap<String, String>,
        litellm_ssl_verify: Option<&VerifySetting>,
    ) -> Result<ManagerState, RawSecretManagerError> {
        let settings = self.settings.clone().unwrap_or_default();
        let file = config_file_path.map(Path::to_path_buf);
        let hooks = Arc::clone(&self.python_hooks);
        let environment = env.clone();
        let verify = litellm_ssl_verify.cloned();
        let mut tasks = JoinSet::new();
        // the custom arm starts the interpreter and imports the user's module, so the selection runs on the blocking pool
        tasks.spawn_blocking(move || {
            let config_file = file.as_deref().map(|file_path| ConfigFile {
                path: file_path,
                python_hooks: hooks.as_ref(),
            });
            select_secret_manager(
                Some(system.as_str()),
                &settings,
                config_file,
                &environment,
                verify.as_ref(),
            )
        });
        tasks
            .join_next()
            .await
            .ok_or(RawSecretManagerError::SelectionMissing)??
            .map_err(RawSecretManagerError::from)
    }

    fn install_if_uninitialized(cell: &SharedManager, state: ManagerState) {
        let mut current = cell.write().unwrap_or_else(PoisonError::into_inner);
        // the NoneType placeholder is no client, so a retry replaces it while a real manager stays
        if current
            .as_ref()
            .is_none_or(|installed| matches!(installed.client, SecretManagerClient::Uninitialized))
        {
            *current = Some(Arc::new(state));
        }
    }
    // LiteLLM returns on secret_manager_client is not None; the NoneType placeholder stands for no client
    fn has_client(snapshot: Option<&ManagerState>) -> bool {
        snapshot.is_some_and(|installed| {
            !matches!(installed.client, SecretManagerClient::Uninitialized)
        })
    }

    async fn resolve_system(
        &self,
        raw_system: &str,
        env: &BTreeMap<String, String>,
        snapshot: Option<&ManagerState>,
    ) -> Result<Option<String>, RawSecretManagerError> {
        if !raw_system.starts_with(ENVIRONMENT_PREFIX) {
            return Ok(Some(raw_system.to_owned()));
        }
        // LiteLLM has no client for the NoneType placeholder, so bootstrap resolution stays on the environment
        let installed =
            snapshot.filter(|state| !matches!(state.client, SecretManagerClient::Uninitialized));
        let request = SecretRequest {
            source: ManagerSource::Snapshot(installed),
            env,
            name: raw_system,
        };
        let resolved = self.lookup.resolve(request).await?;
        Ok(match resolved {
            Some(SecretValue::Text(secret)) => Some(secret.expose_secret().to_owned()),
            Some(SecretValue::Bool(_)) | None => None,
        })
    }
}

// LiteLLM resolves the manager settings on a deep copy, so the config keeps its references for the main pass
fn resolved_settings(
    value: &JsonValue,
    system: &str,
    env: &BTreeMap<String, String>,
) -> Result<KeySettings, RawSecretManagerError> {
    let raw_settings =
        serde_json::from_value::<key_management_settings::RawSettings>(value.clone())?;
    let known_system =
        serde_json::from_value::<KeyManagementSystem>(JsonValue::String(system.to_owned())).ok();
    let raw = key_management_settings::Raw {
        general_settings: key_management_settings::RawGeneral {
            key_management_settings: Some(raw_settings),
            key_management_system: known_system,
        },
    };
    Ok(raw.convert(env)?)
}
