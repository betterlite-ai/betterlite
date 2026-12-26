use std::sync::{Arc, PoisonError, RwLock};

use betterlite_secret_managers::secret_contracts::options::SecretOptions;
use betterlite_secret_managers::secret_contracts::stored_keys::StoredKeyWriter;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_read_dispatch::protocols::SyncSecretReader;
use secrecy::SecretString;
use tokio::runtime::Handle;

struct HttpReader(Arc<dyn StoredKeyWriter>);

impl SyncSecretReader for HttpReader {
    fn sync_read_secret(&self, secret_name: &str) -> Option<SecretString> {
        // LiveSecrets calls this on Tokio's blocking pool. The blocking HTTP exchange
        // refuses even that pool, so drive the same manager's async request there.
        let read = self
            .0
            .async_read_secret(secret_name, SecretOptions::default());
        match Handle::current().block_on(read) {
            Ok(value) => value,
            Err(_error) => {
                tracing::error!("failed to read search setting {secret_name} from the manager");
                None
            }
        }
    }
}

// Boot installs the same Vault or Conjur manager as both reader and writer.
// Adapt only this call's client so LiveSecrets still applies the hosted keys,
// access mode and environment fallback, and the next call sees any reload.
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
    let (SecretManagerClient::Vault(reader) | SecretManagerClient::CyberArk(reader)) =
        &mut Arc::make_mut(&mut state).client
    else {
        return secrets.clone();
    };
    *reader = Arc::new(HttpReader(writer));
    let mut live = secrets.clone();
    Arc::make_mut(&mut live.lookup).manager = Arc::new(RwLock::new(Some(state)));
    live
}
