use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};
use std::{panic, thread};

use betterlite_config::ptu_pricing::load_ptu_cost_flag;
use betterlite_pyhost::call_error::PythonError;
use betterlite_pyhost::json_values::JsonValue;
use betterlite_secret_managers::custom_interface::CustomParams;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::manager::ManagerState;
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_read_dispatch::settings::SecretManagerSettings;
use betterlite_secret_managers::secret_types::{KeyManagementSystem, SecretAccessMode};
use pyo3::types::{PyAnyMethods as _, PyStringMethods as _, PyTypeMethods as _};
use pyo3::{Bound, Py, PyAny, PyErr, PyResult, Python};
use pyo3_async_runtimes::tokio::get_runtime;
use serde::Deserialize;
use serde::de::IntoDeserializer as _;
use serde::de::value::{Error as NameError, StrDeserializer};
use tokio::sync::Mutex as AsyncMutex;

use self::clients::PythonClient;
use self::custom::PythonCustomManager;
use self::error::UserManagerError;

mod clients;
mod custom;
mod error;
mod tests;

const PACKAGE: &str = "betterlite";
const CUSTOM_MODULE: &str = "betterlite.integrations.custom_secret_manager";
const CLIENT: &str = "secret_manager_client";
const SYSTEM: &str = "_key_management_system";
const SETTINGS: &str = "_key_management_settings";
const KMS_RESOURCE: &str = "_google_kms_resource_name";
const AZURE_SECRET_CLIENT: &str = "azure.keyvault.secrets._client.SecretClient";
const GOOGLE_KMS_CLIENT: &str = "KeyManagementServiceClient";

// the module attributes get_secret reads, with the settings as their model_dump_json
pub(crate) struct ManagerInputs {
    pub(crate) client: Option<Py<PyAny>>,
    pub(crate) system: Option<KeyManagementSystem>,
    pub(crate) settings: Option<String>,
}

#[derive(Deserialize)]
struct SettingsDump {
    hosted_keys: Option<Vec<JsonValue>>,
    #[serde(default)]
    access_mode: SecretAccessMode,
    primary_secret_name: Option<String>,
}

type DumpParts = (
    Option<SecretManagerSettings>,
    SecretAccessMode,
    Option<Vec<String>>,
);

// read per session, so a client the user sets or changes reaches the next call as LiteLLM's module read does
pub(crate) fn session_lookup() -> SecretLookup {
    let state = Python::attach(read_state).unwrap_or_else(|error| {
        tracing::error!(
            error = %error,
            "no secret manager reads this call's get_secret names, so they read the environment"
        );
        None
    });
    let lookup = SecretLookup::environment_only();
    if let Some(manager) = state {
        *lookup
            .manager
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(manager));
    }
    lookup
}

pub(crate) fn session_secrets(environment: &BTreeMap<String, String>) -> LiveSecrets {
    LiveSecrets {
        lookup: Arc::new(session_lookup()),
        environment: Arc::new(AsyncMutex::new(environment.clone())),
    }
}

// LiteLLM reads the PTU flag with get_secret_bool, so a router or session built on the Python thread reads it through the user's client too
pub(crate) fn ptu_cost_flag(lookup: &SecretLookup, environment: &BTreeMap<String, String>) -> bool {
    // a Python client's read takes the GIL, and the runtime's block_on panics on a runtime thread, so the read settles on a scoped thread
    Python::attach(|py| {
        py.detach(|| {
            thread::scope(|scope| {
                let read =
                    scope.spawn(|| get_runtime().block_on(load_ptu_cost_flag(lookup, environment)));
                match read.join() {
                    Ok(flag) => flag,
                    Err(payload) => panic::resume_unwind(payload),
                }
            })
        })
    })
}

fn read_state(py: Python<'_>) -> Result<Option<ManagerState>, UserManagerError> {
    let unreadable = |attribute: &'static str, error: PyErr| UserManagerError::Attribute {
        attribute,
        source: PythonError::from_pyerr(py, &error),
    };
    let package = py
        .import(PACKAGE)
        .map_err(|error| unreadable(PACKAGE, error))?;
    let client = package
        .getattr(CLIENT)
        .map_err(|error| unreadable(CLIENT, error))?;
    if client.is_none() {
        return Ok(None);
    }
    let value = package
        .getattr(SYSTEM)
        .and_then(|system| enum_value(&system))
        .map_err(|error| unreadable(SYSTEM, error))?;
    let settings = package
        .getattr(SETTINGS)
        .and_then(|settings| settings_json(&settings))
        .map_err(|error| unreadable(SETTINGS, error))?;
    let inputs = ManagerInputs {
        client: Some(client.unbind()),
        system: value.as_deref().map(parse_system).transpose()?,
        settings,
    };
    manager_state(inputs).map(Some)
}

fn enum_value(system: &Bound<'_, PyAny>) -> PyResult<Option<String>> {
    if system.is_none() {
        return Ok(None);
    }
    system.getattr("value")?.extract::<String>().map(Some)
}

fn settings_json(settings: &Bound<'_, PyAny>) -> PyResult<Option<String>> {
    if settings.is_none() {
        return Ok(None);
    }
    settings
        .call_method0("model_dump_json")?
        .extract::<String>()
        .map(Some)
}

pub(crate) fn manager_state(inputs: ManagerInputs) -> Result<ManagerState, UserManagerError> {
    let (settings, access_mode, hosted_keys) = match inputs.settings.as_deref() {
        Some(dump) => read_dump(dump)?,
        None => (None, SecretAccessMode::ReadOnly, None),
    };
    let client = match inputs.client {
        Some(object) => Python::attach(|py| pick_client(py, &object, inputs.system))?,
        None => SecretManagerClient::Uninitialized,
    };
    Ok(ManagerState {
        client,
        settings,
        system: inputs.system,
        access_mode,
        hosted_keys,
        writer: None,
    })
}

fn parse_system(value: &str) -> Result<KeyManagementSystem, UserManagerError> {
    let name: StrDeserializer<'_, NameError> = value.into_deserializer();
    KeyManagementSystem::deserialize(name).map_err(|source| UserManagerError::System {
        value: value.to_owned(),
        source,
    })
}

fn read_dump(dump: &str) -> Result<DumpParts, UserManagerError> {
    let fields: SettingsDump =
        serde_json::from_str(dump).map_err(|source| UserManagerError::Settings { source })?;
    // LiteLLM hands the custom manager the whole model_dump
    let optional_params: CustomParams =
        serde_json::from_str(dump).map_err(|source| UserManagerError::Settings { source })?;
    // a name is a str, so an item of another type never matches one
    let hosted_keys = fields.hosted_keys.map(|keys| {
        keys.iter()
            .filter_map(|key| key.as_str().map(str::to_owned))
            .collect()
    });
    let settings = SecretManagerSettings {
        primary_secret_name: fields.primary_secret_name,
        optional_params,
    };
    Ok((Some(settings), fields.access_mode, hosted_keys))
}

// get_secret_from_manager's branch order: the Azure and Google KMS clients match by class before the system
fn pick_client(
    py: Python<'_>,
    object: &Py<PyAny>,
    system: Option<KeyManagementSystem>,
) -> Result<SecretManagerClient, UserManagerError> {
    let unreadable = |error: PyErr| UserManagerError::Client {
        source: PythonError::from_pyerr(py, &error),
    };
    let class = object.bind(py).get_type();
    let type_name = class.name().map_err(unreadable)?;
    let class_name = type_name.to_str().map_err(unreadable)?;
    let module = class.module().map_err(unreadable)?;
    let qualified = format!("{}.{class_name}", module.to_str().map_err(unreadable)?);
    let branch = if qualified == AZURE_SECRET_CLIENT {
        Some(KeyManagementSystem::AzureKeyVault)
    } else if class_name == GOOGLE_KMS_CLIENT && system != Some(KeyManagementSystem::AzureKeyVault)
    {
        Some(KeyManagementSystem::GoogleKms)
    } else {
        system
    };
    let reader = |resource| {
        Arc::new(PythonClient {
            object: Arc::new(object.clone_ref(py)),
            kms_resource_name: resource,
        })
    };
    Ok(match branch {
        Some(KeyManagementSystem::AzureKeyVault) => {
            SecretManagerClient::AzureKeyVault(reader(None))
        }
        // only this branch reads _google_kms_resource_name, as LiteLLM's does
        Some(KeyManagementSystem::GoogleKms) => {
            SecretManagerClient::GoogleKms(reader(kms_resource_name(py)?))
        }
        Some(KeyManagementSystem::AwsKms) => SecretManagerClient::AwsKms(reader(None)),
        Some(KeyManagementSystem::GoogleSecretManager) => {
            SecretManagerClient::GoogleSecretManager(reader(None))
        }
        Some(KeyManagementSystem::HashicorpVault) => SecretManagerClient::Vault(reader(None)),
        Some(KeyManagementSystem::Cyberark) => SecretManagerClient::CyberArk(reader(None)),
        Some(KeyManagementSystem::Custom) => custom_client(object.bind(py))?,
        // LiteLLM's aws_secret_manager branch reads only its own AWSSecretsManagerV2, which the package does not ship
        Some(KeyManagementSystem::AwsSecretManager | KeyManagementSystem::Local) | None => {
            SecretManagerClient::Uninitialized
        }
    })
}

fn kms_resource_name(py: Python<'_>) -> Result<Option<String>, UserManagerError> {
    py.import(PACKAGE)
        .and_then(|package| package.getattr(KMS_RESOURCE))
        .and_then(|name| name.extract::<Option<String>>())
        .map_err(|error| UserManagerError::Attribute {
            attribute: KMS_RESOURCE,
            source: PythonError::from_pyerr(py, &error),
        })
}

fn custom_client(object: &Bound<'_, PyAny>) -> Result<SecretManagerClient, UserManagerError> {
    let py = object.py();
    let unreadable = |attribute: &'static str, error: PyErr| UserManagerError::Attribute {
        attribute,
        source: PythonError::from_pyerr(py, &error),
    };
    let base = py
        .import(CUSTOM_MODULE)
        .and_then(|module| module.getattr("CustomSecretManager"))
        .map_err(|error| unreadable(CUSTOM_MODULE, error))?;
    if !object
        .is_instance(&base)
        .map_err(|error| unreadable(CUSTOM_MODULE, error))?
    {
        return Ok(SecretManagerClient::Uninitialized);
    }
    let name = object
        .getattr("secret_manager_name")
        .and_then(|name| name.extract::<String>())
        .map_err(|error| unreadable(CLIENT, error))?;
    Ok(SecretManagerClient::Custom(Arc::new(PythonCustomManager {
        object: Arc::new(object.clone().unbind()),
        name,
    })))
}
