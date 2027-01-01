use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_secret_managers::secret_lookup::{SecretLookup, TokenScope};
use betterlite_server_management::python_hooks::PythonHooks;

use super::error::ConfigLoadError;
use crate::config_boot::raw_secret_manager::RawSecretManager;

pub async fn bootstrap_secrets(
    secrets: Arc<SecretLookup>,
    config: &Config,
    config_file_path: Option<&Path>,
    environment: &BTreeMap<String, String>,
    python_hooks: &Arc<PythonHooks>,
) -> Result<Arc<SecretLookup>, ConfigLoadError> {
    let mut manager = RawSecretManager {
        lookup: secrets.with_tokens(TokenScope::Shared),
        settings: None,
        python_hooks: Arc::clone(python_hooks),
    };
    manager
        .initialize(
            &config.sections.secret_manager_bootstrap,
            config_file_path,
            environment,
            config.litellm_settings.ssl_verify.as_ref(),
        )
        .await
        .map_err(|source| ConfigLoadError::SecretsManager(Box::new(source)))?;
    Ok(secrets)
}
