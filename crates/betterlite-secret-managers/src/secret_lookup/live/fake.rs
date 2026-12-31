use std::collections::BTreeMap;
use std::future::ready;
use std::sync::{Arc, Mutex, PoisonError};

use secrecy::SecretString;
use tokio::sync::Mutex as AsyncMutex;

use super::LiveSecrets;
use crate::secret_contracts::SecretFuture;
use crate::secret_lookup::SecretLookup;
use crate::secret_lookup::manager::ManagerState;
use crate::secret_read_dispatch::SecretManagerClient;
use crate::secret_read_dispatch::protocols::{
    AwsSecretsManagerClient, AwsSecretsManagerError, ManagerSecretReader, ReaderFuture,
};
use crate::secret_read_dispatch::settings::SecretManagerSettings;
use crate::secret_types::{KeyManagementSystem, SecretAccessMode};

// a manager whose answers a test may change between reads, and which records every name it was asked for
#[derive(Default)]
pub struct RecordingReader {
    pub answers: Mutex<BTreeMap<String, String>>,
    pub reads: Mutex<Vec<String>>,
}

impl RecordingReader {
    fn answer(&self, secret_name: &str) -> Option<SecretString> {
        self.reads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(secret_name.to_owned());
        self.answers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(secret_name)
            .map(|value| SecretString::from(value.as_str()))
    }
}

impl ManagerSecretReader for RecordingReader {
    fn read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
    ) -> ReaderFuture<'borrowed> {
        Box::pin(ready(self.answer(secret_name)))
    }
}

impl AwsSecretsManagerClient for RecordingReader {
    fn read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        _primary_secret_name: Option<&'borrowed str>,
    ) -> SecretFuture<'borrowed, Option<SecretString>, AwsSecretsManagerError> {
        Box::pin(ready(Ok(self.answer(secret_name))))
    }
}

// the reader installed as a read_only Vault manager in a fresh lookup's manager cell
#[must_use]
pub fn live_with_reader(
    reader: Arc<RecordingReader>,
    hosted_keys: Option<Vec<String>>,
    environment: Arc<AsyncMutex<BTreeMap<String, String>>>,
) -> LiveSecrets {
    let state = ManagerState {
        client: SecretManagerClient::Vault(reader),
        settings: Some(SecretManagerSettings::default()),
        system: Some(KeyManagementSystem::HashicorpVault),
        access_mode: SecretAccessMode::ReadOnly,
        hosted_keys,
        writer: None,
    };
    let lookup = SecretLookup::environment_only();
    *lookup
        .manager
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(state));
    LiveSecrets {
        lookup: Arc::new(lookup),
        environment,
    }
}
