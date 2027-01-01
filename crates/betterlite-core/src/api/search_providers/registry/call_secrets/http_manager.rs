use std::sync::{Arc, PoisonError, RwLock};

use betterlite_secret_managers::secret_contracts::options::SecretOptions;
use betterlite_secret_managers::secret_contracts::stored_keys::StoredKeyWriter;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_read_dispatch::protocols::{
    ManagerSecretReader, ReaderFuture,
};
use secrecy::SecretString;

struct HttpReader(Arc<dyn StoredKeyWriter>);

impl ManagerSecretReader for HttpReader {
    fn read_secret<'call>(&'call self, secret_name: &'call str) -> ReaderFuture<'call> {
        Box::pin(self.read(secret_name))
    }
}

impl HttpReader {
    async fn read(&self, secret_name: &str) -> Option<SecretString> {
        let read = self
            .0
            .async_read_secret(secret_name, SecretOptions::default());
        match read.await {
            Ok(value) => value,
            Err(_error) => {
                tracing::error!("failed to read search setting {secret_name} from the manager");
                None
            }
        }
    }
}

// Adapt only this call's reader so the next search sees any manager reload.
pub(super) fn for_call(secrets: &LiveSecrets) -> LiveSecrets {
    let current = secrets
        .lookup
        .manager
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let Some(mut state) = current else {
        return secrets.clone();
    };
    let Some(writer) = state.writer.clone() else {
        return secrets.clone();
    };
    let reader = match &mut Arc::make_mut(&mut state).client {
        SecretManagerClient::Vault(reader) | SecretManagerClient::CyberArk(reader) => reader,
        SecretManagerClient::AzureKeyVault(_)
        | SecretManagerClient::GoogleKms(_)
        | SecretManagerClient::AwsKms(_)
        | SecretManagerClient::AwsSecretManager(_)
        | SecretManagerClient::GoogleSecretManager(_)
        | SecretManagerClient::Custom(_)
        | SecretManagerClient::Infisical(_)
        | SecretManagerClient::Uninitialized => return secrets.clone(),
    };
    *reader = Arc::new(HttpReader(writer));
    let mut live = secrets.clone();
    Arc::make_mut(&mut live.lookup).manager = Arc::new(RwLock::new(Some(state)));
    live
}
