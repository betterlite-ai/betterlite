use std::sync::Arc;

use secrecy::SecretString;
use tokio::runtime::{Builder, Handle};
use typewit::TypeEq;

use super::protocols::{CyberArkProbe, ManagerSecretReader, ReaderFuture, VaultProbe};
use crate::cyberark::CyberArkSecretManager;
use crate::cyberark::transport::ConjurTransport;
use crate::secret_contracts::BaseSecretManager;
use crate::secret_contracts::options::SecretOptions;
use crate::vault::HashicorpSecretManager;
use crate::vault::transport::VaultTransport;

// Both managers own the cached read, the namespace handling and the failure log LiteLLM performs
async fn base_read<M>(manager: &M, name: &str) -> Option<SecretString>
where
    M: BaseSecretManager,
{
    manager
        .async_read_secret(name, SecretOptions::default())
        .await
        .ok()
        .flatten()
}

impl<T: VaultTransport + 'static> ManagerSecretReader for HashicorpSecretManager<T> {
    fn vault_client(self: Arc<Self>) -> Option<VaultProbe> {
        TypeEq::<Arc<Self>, VaultProbe>::with_any().map(|same| same.to_right(self))
    }

    fn read_secret<'call>(&'call self, secret_name: &'call str) -> ReaderFuture<'call> {
        Box::pin(base_read(self, secret_name))
    }
}

impl<T: ConjurTransport + 'static> ManagerSecretReader for CyberArkSecretManager<T> {
    fn cyberark_client(self: Arc<Self>) -> Option<CyberArkProbe> {
        TypeEq::<Arc<Self>, CyberArkProbe>::with_any().map(|same| same.to_right(self))
    }

    fn read_secret<'call>(&'call self, secret_name: &'call str) -> ReaderFuture<'call> {
        Box::pin(base_read(self, secret_name))
    }
}

// Only callers outside Tokio use the synchronous manager contract.
pub(crate) fn sync_read<M>(
    manager: &M,
    name: &str,
    options: SecretOptions<'_, M::Params>,
) -> Result<Option<SecretString>, M::Error>
where
    M: BaseSecretManager,
{
    if Handle::try_current().is_ok() {
        tracing::error!("a synchronous secret read cannot run inside Tokio");
        return Ok(None);
    }
    match Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime.block_on(manager.async_read_secret(name, options)),
        Err(error) => {
            tracing::error!(%error, "could not start a secret manager runtime");
            Ok(None)
        }
    }
}
