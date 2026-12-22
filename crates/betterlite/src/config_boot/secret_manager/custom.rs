use std::path::Path;
use std::sync::Arc;

use betterlite_config::sections::key_management_settings::Settings;
use betterlite_secret_managers::custom_loader::CustomLoaderError;
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_server_management::python_hooks::secret_manager::load_secret_manager;
use betterlite_server_management::python_hooks::{HooksError, PythonHooks};

use super::super::error::ConfigBootError;
use super::step_error;

#[derive(Clone, Copy)]
pub struct ConfigFile<'config> {
    pub path: &'config Path,
    pub python_hooks: &'config PythonHooks,
}

pub(super) fn custom_client(
    settings: &Settings,
    config_file: Option<ConfigFile<'_>>,
) -> Result<Option<SecretManagerClient>, ConfigBootError> {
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
        other @ HooksError::Interpreter { .. }
        | other @ HooksError::InterpreterTask { .. }
        | other @ HooksError::InterpreterMissing
        | other @ HooksError::RuntimeStarting
        | other @ HooksError::Load { .. }
        | other @ HooksError::SecretManager { .. }
        | other @ HooksError::CallbackIsClass { .. }
        | other @ HooksError::CallbackNotDispatchable { .. }
        | other @ HooksError::Validate { .. }
        | other @ HooksError::Call(_)
        | other @ HooksError::StartupSpec { .. }
        | other @ HooksError::Startup { .. } => {
            step_error("loading the custom secret manager", other)
        }
    })?;
    Ok(Some(SecretManagerClient::Custom(Arc::new(manager))))
}
