use secrecy::SecretString;
use std::sync::Arc;
use typewit::TypeEq;

use super::protocols::{CyberArkProbe, SyncSecretReader, VaultProbe};
use crate::cyberark::CyberArkSecretManager;
use crate::cyberark::transport::ConjurTransport;
use crate::secret_contracts::BaseSecretManager;
use crate::secret_contracts::options::SecretOptions;
use crate::vault::HashicorpSecretManager;
use crate::vault::transport::VaultTransport;

// Both managers own the cached read, the namespace handling and the failure log LiteLLM performs
impl<T: VaultTransport + 'static> SyncSecretReader for HashicorpSecretManager<T> {
    fn vault_client(self: Arc<Self>) -> Option<VaultProbe> {
        TypeEq::<Arc<Self>, VaultProbe>::with_any().map(|same| same.to_right(self))
    }

    fn sync_read_secret(&self, secret_name: &str) -> Option<SecretString> {
        <Self as BaseSecretManager>::sync_read_secret(self, secret_name, SecretOptions::default())
            .ok()
            .flatten()
    }
}

impl<T: ConjurTransport + 'static> SyncSecretReader for CyberArkSecretManager<T> {
    fn cyberark_client(self: Arc<Self>) -> Option<CyberArkProbe> {
        TypeEq::<Arc<Self>, CyberArkProbe>::with_any().map(|same| same.to_right(self))
    }

    fn sync_read_secret(&self, secret_name: &str) -> Option<SecretString> {
        <Self as BaseSecretManager>::sync_read_secret(self, secret_name, SecretOptions::default())
            .ok()
            .flatten()
    }
}
