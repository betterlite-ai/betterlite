use betterlite_db::resource_repository::credential::CredentialError;
use betterlite_db::resource_rows::ResourceRowsError;
use betterlite_router::deployment_identity::error::InvalidDeployment;
use betterlite_router::router_runtime_settings::error::RouterSettingsError;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_server_management::db_row_decrypt::error::DbRowDecryptError;
use betterlite_server_ops::config_overlay_port::ConfigOverlayPortError;
use thiserror::Error;

use super::ports::ConfigParamError;
use crate::config_boot::error::ConfigBootError;
use crate::db_config_overlay::error::OverlayError;

#[derive(Debug, Error)]
pub enum DeploymentSyncError {
    #[error(transparent)]
    ConfigParam(#[from] ConfigParamError),
    #[error(transparent)]
    Config(#[from] ConfigOverlayPortError),
    #[error(transparent)]
    Overlay(#[from] OverlayError),
    #[error(transparent)]
    RouterSettings(#[from] RouterSettingsError),
    #[error(transparent)]
    DbRow(#[from] DbRowDecryptError),
    #[error(transparent)]
    Secret(#[from] SecretLookupError),
    #[error(transparent)]
    Credentials(#[from] CredentialError),
    #[error(transparent)]
    CredentialRow(#[from] ResourceRowsError),
    #[error(transparent)]
    Deployment(#[from] InvalidDeployment),
    #[error(transparent)]
    ConfigBoot(#[from] ConfigBootError),
    #[error("config field {field} must be a list")]
    NotAList { field: &'static str },
    #[error("config field {field} must be a mapping")]
    NotAMapping { field: &'static str },
    #[error("config model_list entry {index} is not a mapping")]
    ModelEntry { index: usize },
    #[error("config model_list entry {index} has no model_name string")]
    ModelName { index: usize },
    #[error("config model_list entry {index} litellm_params is not a mapping")]
    ModelParams { index: usize },
    #[error("config model_list entry {index} model_info is not a mapping")]
    ModelInfo { index: usize },
    #[error("config model_list entry {index} model_info.id is not a string")]
    ModelId { index: usize },
}
