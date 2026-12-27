use super::{conjur_http::ConjurHttpTransport, vault_http::VaultHttpTransport};
use secrecy::SecretString;
use std::sync::Arc;
use typewit::TypeEq;

use super::protocols::SyncSecretReader;
use crate::cyberark::CyberArkSecretManager;
use crate::cyberark::transport::ConjurTransport;
use crate::secret_contracts::BaseSecretManager;
use crate::secret_contracts::options::SecretOptions;
use crate::vault::HashicorpSecretManager;
use crate::vault::transport::VaultTransport;

// Both managers own the cached read, the namespace handling and the failure log LiteLLM performs
impl<T: VaultTransport + 'static> SyncSecretReader for HashicorpSecretManager<T> {
    fn vault_client(self: Arc<Self>) -> Option<Arc<HashicorpSecretManager<VaultHttpTransport>>> {
        Some(
            TypeEq::<Arc<Self>, Arc<HashicorpSecretManager<VaultHttpTransport>>>::with_any()?
                .to_right(self),
        )
    }

    fn sync_read_secret(&self, secret_name: &str) -> Option<SecretString> {
        <Self as BaseSecretManager>::sync_read_secret(self, secret_name, SecretOptions::default())
            .ok()
            .flatten()
    }
}

impl<T: ConjurTransport + 'static> SyncSecretReader for CyberArkSecretManager<T> {
    fn cyberark_client(self: Arc<Self>) -> Option<Arc<CyberArkSecretManager<ConjurHttpTransport>>> {
        Some(
            TypeEq::<Arc<Self>, Arc<CyberArkSecretManager<ConjurHttpTransport>>>::with_any()?
                .to_right(self),
        )
    }

    fn sync_read_secret(&self, secret_name: &str) -> Option<SecretString> {
        <Self as BaseSecretManager>::sync_read_secret(self, secret_name, SecretOptions::default())
            .ok()
            .flatten()
    }
}
