use std::path::Path;
use std::sync::Arc;

use betterlite_config::sections::key_management_settings::Settings;
use betterlite_secret_managers::custom_interface::CustomSecretManager;
use betterlite_secret_managers::custom_loader::CustomLoaderError;
use betterlite_secret_managers::secret_contracts::stored_keys::StoredKeyWriter;
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_server_management::python_hooks::secret_manager::{
    PythonSecretManager, load_secret_manager,
};
use betterlite_server_management::python_hooks::{HooksError, PythonHooks};

use super::super::error::ConfigBootError;
use super::{SelectedClient, step_error};

#[derive(Clone, Copy)]
pub struct ConfigFile<'config> {
    pub path: &'config Path,
    pub python_hooks: &'config PythonHooks,
}

pub(super) fn custom_client(
    settings: &Settings,
    config_file: Option<ConfigFile<'_>>,
) -> Result<SelectedClient, ConfigBootError> {
    let Some(file) = config_file else {
        return Err(ConfigBootError::CustomManagerConfigPath);
    };
    let manager = load_secret_manager(
        file.python_hooks,
        Some(file.path),
        settings.custom_secret_manager.as_deref(),
    )
    .map_err(|error| match error {
        HooksError::SecretManager {
            source: CustomLoaderError::MissingManager,
        } => ConfigBootError::CustomManagerField,
        other @ (HooksError::Interpreter { .. }
        | HooksError::InterpreterTask { .. }
        | HooksError::InterpreterMissing
        | HooksError::RuntimeStarting
        | HooksError::Load { .. }
        | HooksError::SecretManager { .. }
        | HooksError::CallbackIsClass { .. }
        | HooksError::CallbackNotDispatchable { .. }
        | HooksError::Validate { .. }
        | HooksError::Call(_)
        | HooksError::StartupSpec { .. }
        | HooksError::Startup { .. }) => step_error("loading the custom secret manager", other),
    })?;
    let manager = Arc::new(manager);
    let client: Arc<dyn CustomSecretManager> = Arc::<PythonSecretManager>::clone(&manager);
    let writer: Arc<dyn StoredKeyWriter> = manager;
    Ok((SecretManagerClient::Custom(client), Some(writer)))
}
