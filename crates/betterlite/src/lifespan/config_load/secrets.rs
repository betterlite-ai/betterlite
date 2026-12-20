use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server::shared_ports::secrets::production_secret_lookup;

use super::error::ConfigLoadError;
use crate::config_boot::raw_secret_manager::RawSecretManager;

pub fn bootstrap_secrets(
    config: &Config,
    config_file_path: Option<&Path>,
    environment: &BTreeMap<String, String>,
) -> Result<Arc<SecretLookup>, ConfigLoadError> {
    let mut manager = RawSecretManager::new(production_secret_lookup(environment));
    manager
        .initialize(
            &config.sections.secret_manager_bootstrap,
            config_file_path,
            environment,
            config.litellm_settings.ssl_verify.as_ref(),
        )
        .map_err(|source| ConfigLoadError::SecretsManager(Box::new(source)))?;
    Ok(Arc::new(manager.lookup))
}
