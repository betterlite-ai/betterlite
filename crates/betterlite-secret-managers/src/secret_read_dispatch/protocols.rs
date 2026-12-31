use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;

use secrecy::SecretString;

use super::{conjur_http::ConjurHttpTransport, vault_http::VaultHttpTransport};
use crate::aws_kms::AwsKmsError;
use crate::cyberark::CyberArkSecretManager;
use crate::google_kms::GoogleKmsError;
use crate::google_secret_manager::GoogleSecretManagerError;
use crate::secret_contracts::SecretFuture;
use crate::vault::HashicorpSecretManager;

#[derive(Debug)]
pub struct AzureSecret {
    pub value: Option<SecretString>,
}

#[derive(Debug, thiserror::Error)]
pub enum AzureKeyVaultError {
    #[error("Azure Key Vault request failed")]
    Transport(#[source] io::Error),
}

pub trait AzureKeyVaultClient: Send + Sync {
    fn get_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
    ) -> SecretFuture<'borrowed, AzureSecret, AzureKeyVaultError>;
}

#[derive(Debug)]
pub struct GoogleKmsDecryptRequest<'request> {
    pub name: &'request str,
    pub ciphertext: &'request [u8],
}

pub trait GoogleKmsClient: Send + Sync {
    fn resource_name(&self) -> &str;

    fn decrypt<'borrowed>(
        &'borrowed self,
        request: GoogleKmsDecryptRequest<'borrowed>,
    ) -> SecretFuture<'borrowed, Vec<u8>, GoogleKmsError>;
}

pub trait AwsKmsClient: Send + Sync {
    fn decrypt<'borrowed>(
        &'borrowed self,
        ciphertext_blob: &'borrowed [u8],
    ) -> SecretFuture<'borrowed, Vec<u8>, AwsKmsError>;
}

#[derive(Debug, thiserror::Error)]
pub enum AwsSecretsManagerError {
    #[error("AWS Secrets Manager request failed")]
    Transport(#[source] io::Error),
}

pub trait AwsSecretsManagerClient: Send + Sync {
    fn read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        primary_secret_name: Option<&'borrowed str>,
    ) -> SecretFuture<'borrowed, Option<SecretString>, AwsSecretsManagerError>;
}

pub trait GoogleSecretManagerClient: Send + Sync {
    // ast-grep-ignore: no-long-names
    fn get_secret_from_google_secret_manager<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
    ) -> SecretFuture<'borrowed, Option<SecretString>, GoogleSecretManagerError>;
}

pub type VaultProbe = Arc<HashicorpSecretManager<VaultHttpTransport>>;
pub type CyberArkProbe = Arc<CyberArkSecretManager<ConjurHttpTransport>>;

pub type ReaderFuture<'borrowed> =
    Pin<Box<dyn Future<Output = Option<SecretString>> + Send + 'borrowed>>;

// Vault and CyberArk both swallow every read failure into None in LiteLLM
pub trait ManagerSecretReader: Send + Sync {
    fn read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
    ) -> ReaderFuture<'borrowed>;

    fn vault_client(self: Arc<Self>) -> Option<VaultProbe> {
        None
    }

    fn cyberark_client(self: Arc<Self>) -> Option<CyberArkProbe> {
        None
    }
}

#[derive(Debug)]
pub struct InfisicalSecret {
    pub secret_value: Option<SecretString>,
}

#[derive(Debug, thiserror::Error)]
pub enum InfisicalError {
    #[error("Infisical request failed")]
    Transport(#[source] io::Error),
}

pub trait InfisicalClient: Send + Sync {
    fn get_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
    ) -> SecretFuture<'borrowed, InfisicalSecret, InfisicalError>;
}
