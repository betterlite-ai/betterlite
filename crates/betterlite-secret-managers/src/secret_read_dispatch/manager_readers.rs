use std::sync::Arc;

use typewit::TypeEq;

use super::protocols::{CyberArkProbe, ManagerSecretReader, ReaderFuture, VaultProbe};
use crate::cyberark::CyberArkSecretManager;
use crate::cyberark::transport::ConjurTransport;
use crate::secret_contracts::BaseSecretManager;
use crate::secret_contracts::options::SecretOptions;
use crate::vault::HashicorpSecretManager;
use crate::vault::transport::VaultTransport;

// Both managers own the cached read, the namespace handling and the failure log LiteLLM performs
impl<T: VaultTransport + 'static> ManagerSecretReader for HashicorpSecretManager<T> {
    fn vault_client(self: Arc<Self>) -> Option<VaultProbe> {
        TypeEq::<Arc<Self>, VaultProbe>::with_any().map(|same| same.to_right(self))
    }

    fn read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
    ) -> ReaderFuture<'borrowed> {
        Box::pin(async move {
            <Self as BaseSecretManager>::async_read_secret(
                self,
                secret_name,
                SecretOptions::default(),
            )
            .await
            .ok()
            .flatten()
        })
    }
}

impl<T: ConjurTransport + 'static> ManagerSecretReader for CyberArkSecretManager<T> {
    fn cyberark_client(self: Arc<Self>) -> Option<CyberArkProbe> {
        TypeEq::<Arc<Self>, CyberArkProbe>::with_any().map(|same| same.to_right(self))
    }

    fn read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
    ) -> ReaderFuture<'borrowed> {
        Box::pin(async move {
            <Self as BaseSecretManager>::async_read_secret(
                self,
                secret_name,
                SecretOptions::default(),
            )
            .await
            .ok()
            .flatten()
        })
    }
}
