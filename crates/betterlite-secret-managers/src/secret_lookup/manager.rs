use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use secrecy::SecretString;

use super::SecretValue;
use super::values::literal_value;
use crate::secret_contracts::stored_keys::StoredKeyWriter;
use crate::secret_read_dispatch::settings::SecretManagerSettings;
use crate::secret_read_dispatch::{self, ReadMode, ReadOptions, SecretManagerClient};
use crate::secret_types::{KeyManagementSystem, SecretAccessMode};

pub type SharedManager = Arc<RwLock<Option<Arc<ManagerState>>>>;

#[derive(Clone)]
pub struct ManagerState {
    pub client: SecretManagerClient,
    pub settings: Option<SecretManagerSettings>,
    pub system: Option<KeyManagementSystem>,
    pub access_mode: SecretAccessMode,
    pub hosted_keys: Option<Vec<String>>,
    pub writer: Option<Arc<dyn StoredKeyWriter>>,
}

pub(super) async fn read(
    manager: &ManagerState,
    environment: &BTreeMap<String, String>,
    secret_name: &str,
    mode: ReadMode,
) -> Option<SecretValue> {
    let key_manager = match &manager.hosted_keys {
        Some(keys) if !keys.iter().any(|key| key.as_str() == secret_name) => {
            KeyManagementSystem::Local
        }
        _ => manager.system.unwrap_or(KeyManagementSystem::Local),
    };
    let read = secret_read_dispatch::read(
        &manager.client,
        Some(key_manager),
        secret_name,
        ReadOptions {
            settings: manager.settings.as_ref(),
            writer: manager.writer.as_deref(),
            mode,
        },
        environment,
    )
    .await;
    match read {
        Ok(Some(text)) => Some(literal_value(text)),
        Ok(None) => None,
        Err(error) => {
            tracing::error!(
                "Defaulting to os.environ value for key={secret_name}. An exception occurred - {error}."
            );
            environment
                .get(secret_name)
                .map(|text| literal_value(SecretString::from(text.as_str())))
        }
    }
}
