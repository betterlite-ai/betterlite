use std::path::Path;
use std::sync::Arc;

use betterlite_config::sections::key_management_settings::Settings;
use betterlite_pyhost::instance_loader::LoadError;
use betterlite_secret_managers::custom_loader::CustomLoaderError;
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_server_management::python_hooks::secret_manager::PythonManagerRuntimeError;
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
    let manager = file
        .python_hooks
        .load_secret_manager(Some(file.path), settings.custom_secret_manager.as_deref())
        .map_err(|error| {
            if is_missing_manager(&error) {
                ConfigBootError::CustomManagerField
            } else {
                step_error("loading the custom secret manager", error)
            }
        })?;
    Ok(Some(SecretManagerClient::Custom(Arc::new(manager))))
}

fn is_missing_manager(error: &HooksError) -> bool {
    let HooksError::Load { source, .. } = error else {
        return false;
    };
    let LoadError::External(cause) = &**source else {
        return false;
    };
    matches!(
        cause.downcast_ref::<CustomLoaderError<PythonManagerRuntimeError>>(),
        Some(CustomLoaderError::MissingManager)
    )
}
