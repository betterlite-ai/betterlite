use std::sync::{Arc, PoisonError};

use betterlite_secret_managers::custom_interface::CustomParams;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::manager::ManagerState;
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_read_dispatch::protocols::SyncSecretReader;
use betterlite_secret_managers::secret_read_dispatch::settings::SecretManagerSettings;
use betterlite_secret_managers::secret_types::{KeyManagementSystem, SecretAccessMode};
use pyo3::prelude::*;
use pyo3::types::IntoPyDict as _;
use secrecy::SecretString;
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde::de::IntoDeserializer as _;
use serde::de::value::{Error as ValueError, StrDeserializer};

// The module's manager attributes as plain values, so a test builds a manager without the installed package.
pub(crate) struct ManagerInputs {
    pub(crate) client: Option<Py<PyAny>>,
    pub(crate) system: Option<KeyManagementSystem>,
    // _key_management_settings.model_dump_json(), or None when the attribute is None
    pub(crate) settings: Option<String>,
}

// The KeyManagementSettings fields get_secret reads; the dump's other fields stay with the manager.
#[derive(Deserialize)]
struct SettingsDump {
    #[serde(default)]
    hosted_keys: Option<Vec<HostedKey>>,
    #[serde(default)]
    access_mode: SecretAccessMode,
    #[serde(default)]
    primary_secret_name: Option<String>,
}

// hosted_keys is list[JsonValue], and only a str item can ever equal a secret name.
#[derive(Deserialize)]
#[serde(untagged)]
enum HostedKey {
    Name(String),
    Other(IgnoredAny),
}

// A user object that reads a secret through sync_read_secret(secret_name=...), as Vault and CyberArk clients do.
struct PythonReader {
    object: Py<PyAny>,
}

impl PythonReader {
    fn read(&self, py: Python<'_>, secret_name: &str) -> PyResult<Option<String>> {
        let kwargs = [("secret_name", secret_name)].into_py_dict(py)?;
        let answer = self
            .object
            .bind(py)
            .call_method("sync_read_secret", (), Some(&kwargs))?;
        answer.extract::<Option<String>>()
    }
}

impl SyncSecretReader for PythonReader {
    fn sync_read_secret(&self, secret_name: &str) -> Option<SecretString> {
        match Python::attach(|py| self.read(py, secret_name)) {
            Ok(answer) => answer.map(SecretString::from),
            Err(error) => {
                // LiteLLM's handler turns a failed read into its ValueError, so the read goes to the environment
                tracing::error!(
                    "the secret manager's sync_read_secret failed for {secret_name}: {error}"
                );
                None
            }
        }
    }
}

// get_secret_from_manager's branch for the configured system; a system with no Python client here reads nothing.
fn manager_client(object: Py<PyAny>, system: Option<KeyManagementSystem>) -> SecretManagerClient {
    let reader = Arc::new(PythonReader { object });
    match system {
        Some(KeyManagementSystem::HashicorpVault) => SecretManagerClient::Vault(reader),
        Some(KeyManagementSystem::Cyberark) => SecretManagerClient::CyberArk(reader),
        Some(
            KeyManagementSystem::AwsKms
            | KeyManagementSystem::AwsSecretManager
            | KeyManagementSystem::GoogleSecretManager
            | KeyManagementSystem::GoogleKms
            | KeyManagementSystem::AzureKeyVault
            | KeyManagementSystem::Local
            | KeyManagementSystem::Custom,
        )
        | None => SecretManagerClient::Uninitialized,
    }
}

pub(crate) fn manager_state(inputs: ManagerInputs) -> Option<ManagerState> {
    let object = inputs.client?;
    let parsed = inputs
        .settings
        .as_deref()
        .map(serde_json::from_str::<SettingsDump>)
        .transpose();
    let dump = match parsed {
        Ok(dump) => dump,
        Err(error) => {
            tracing::error!("_key_management_settings is not a KeyManagementSettings: {error}");
            return None;
        }
    };
    let access_mode = dump
        .as_ref()
        .map_or(SecretAccessMode::ReadOnly, |fields| fields.access_mode);
    let hosted_keys = dump
        .as_ref()
        .and_then(|fields| fields.hosted_keys.as_ref())
        .map(|keys| {
            keys.iter()
                .filter_map(|key| match key {
                    HostedKey::Name(name) => Some(name.clone()),
                    HostedKey::Other(IgnoredAny) => None,
                })
                .collect()
        });
    Some(ManagerState {
        client: manager_client(object, inputs.system),
        settings: dump.map(|fields| SecretManagerSettings {
            primary_secret_name: fields.primary_secret_name,
            optional_params: CustomParams::new(),
        }),
        system: inputs.system,
        access_mode,
        hosted_keys,
        writer: None,
    })
}

// The attributes a user sets on the betterlite module, read when a session is built, as LiteLLM reads its module.
fn module_inputs(py: Python<'_>) -> PyResult<Option<ManagerInputs>> {
    let module = py.import("betterlite")?;
    let client = module.getattr("secret_manager_client")?;
    if client.is_none() {
        return Ok(None);
    }
    let member = module.getattr("_key_management_system")?;
    let system = if member.is_none() {
        None
    } else {
        let value = member.getattr("value")?.extract::<String>()?;
        let named: StrDeserializer<'_, ValueError> = value.as_str().into_deserializer();
        match KeyManagementSystem::deserialize(named) {
            Ok(parsed) => Some(parsed),
            Err(error) => {
                tracing::error!("_key_management_system is not a KeyManagementSystem: {error}");
                return Ok(None);
            }
        }
    };
    let dumped = module.getattr("_key_management_settings")?;
    let settings = if dumped.is_none() {
        None
    } else {
        Some(
            dumped
                .call_method0("model_dump_json")?
                .extract::<String>()?,
        )
    };
    Ok(Some(ManagerInputs {
        client: Some(client.unbind()),
        system,
        settings,
    }))
}

pub(crate) fn session_lookup() -> SecretLookup {
    let lookup = SecretLookup::environment_only();
    let state = Python::attach(|py| match module_inputs(py) {
        Ok(inputs) => inputs.and_then(manager_state),
        Err(error) => {
            tracing::error!("the betterlite secret manager attributes could not be read: {error}");
            None
        }
    });
    if let Some(manager) = state {
        *lookup
            .manager
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(manager));
    }
    lookup
}
