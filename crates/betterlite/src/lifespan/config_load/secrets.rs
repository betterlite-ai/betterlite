use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_secret_managers::secret_lookup::SecretLookup;

use super::error::ConfigLoadError;
use crate::config_boot::raw_secret_manager::RawSecretManager;

pub fn bootstrap_secrets(
    secrets: Arc<SecretLookup>,
    config: &Config,
    config_file_path: Option<&Path>,
    environment: &BTreeMap<String, String>,
) -> Result<Arc<SecretLookup>, ConfigLoadError> {
    let mut manager = RawSecretManager::new(SecretLookup::clone(secrets.as_ref()));
    manager
        .initialize(
            &config.sections.secret_manager_bootstrap,
            config_file_path,
            environment,
            config.litellm_settings.ssl_verify.as_ref(),
        )
        .map_err(|source| ConfigLoadError::SecretsManager(Box::new(source)))?;
    Ok(secrets)
}
