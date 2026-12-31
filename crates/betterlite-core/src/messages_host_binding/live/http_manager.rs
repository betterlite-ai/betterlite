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
                Ok(value) => value,
                Err(_error) => {
                    tracing::error!(
                        "failed to read Messages setting {secret_name} from the manager"
                    );
                    None
                }
            }
        })
    }
}

// Keep the manager's cache and access policy, leaving the shared cell available for reloads.
pub(super) fn for_call(secrets: &LiveSecrets) -> Option<LiveSecrets> {
    let mut state = secrets
        .lookup
        .manager
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()?;
    let writer = Arc::clone(state.writer.as_ref()?);
    let reader = match &mut Arc::make_mut(&mut state).client {
        SecretManagerClient::Vault(reader) | SecretManagerClient::CyberArk(reader) => reader,
        SecretManagerClient::AzureKeyVault(_)
        | SecretManagerClient::GoogleKms(_)
        | SecretManagerClient::AwsKms(_)
        | SecretManagerClient::AwsSecretManager(_)
        | SecretManagerClient::GoogleSecretManager(_)
        | SecretManagerClient::Custom(_)
        | SecretManagerClient::Infisical(_)
        | SecretManagerClient::Uninitialized => return None,
    };
    *reader = Arc::new(HttpReader(writer));
    let mut live = secrets.clone();
    Arc::make_mut(&mut live.lookup).manager = Arc::new(RwLock::new(Some(state)));
    Some(live)
}
