use std::sync::{Arc, PoisonError, RwLock};

use betterlite_secret_managers::secret_contracts::options::SecretOptions;
use betterlite_secret_managers::secret_contracts::stored_keys::StoredKeyWriter;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_read_dispatch::protocols::{
    ManagerSecretReader, ReaderFuture,
};

struct HttpReader(Arc<dyn StoredKeyWriter>);

impl ManagerSecretReader for HttpReader {
    fn read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
    ) -> ReaderFuture<'borrowed> {
        Box::pin(async move {
            let read = self
                .0
                .async_read_secret(secret_name, SecretOptions::default());
            match read.await {
                Ok(answer) => answer,
                Err(error) => {
                    tracing::error!(
                        "Failed to read {secret_name} from the secret manager: {error}"
                    );
                    None
                }
            }
        })
    }
}

// Vault and CyberArk expose the same manager's async read on their writer until B10205 makes the lookup async.
pub(super) fn http_reader(secrets: &LiveSecrets) -> Option<LiveSecrets> {
    let mut manager = secrets
        .lookup
        .manager
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()?;
    let writer = Arc::clone(manager.writer.as_ref()?);
    match &mut Arc::make_mut(&mut manager).client {
        SecretManagerClient::Vault(reader) | SecretManagerClient::CyberArk(reader) => {
            *reader = Arc::new(HttpReader(writer));
        }
        SecretManagerClient::AzureKeyVault(_)
        | SecretManagerClient::GoogleKms(_)
        | SecretManagerClient::AwsKms(_)
        | SecretManagerClient::AwsSecretManager(_)
        | SecretManagerClient::GoogleSecretManager(_)
        | SecretManagerClient::Custom(_)
        | SecretManagerClient::Infisical(_)
        | SecretManagerClient::Uninitialized => return None,
    }
    let mut snapshot = secrets.clone();
    Arc::make_mut(&mut snapshot.lookup).manager = Arc::new(RwLock::new(Some(manager)));
    Some(snapshot)
}
