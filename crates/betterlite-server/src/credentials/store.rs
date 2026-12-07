use async_trait::async_trait;
use betterlite_db::resource_rows::credential::CredentialItem as CredentialRow;
use betterlite_server_management::credential_store as shared;

pub type CredentialStoreError = shared::CredentialStoreError;

#[async_trait]
pub trait CredentialStore: Send + Sync {
    async fn create(
        &self,
        credential: &CredentialRow,
        actor: Option<&str>,
    ) -> Result<(), CredentialStoreError>;

    async fn find_by_name(
        &self,
        credential_name: &str,
    ) -> Result<Option<CredentialRow>, CredentialStoreError>;

    async fn update(
        &self,
        credential_name: &str,
        credential: &CredentialRow,
        actor: Option<&str>,
    ) -> Result<(), CredentialStoreError>;

    // true when a row was deleted
    async fn delete(&self, credential_name: &str) -> Result<bool, CredentialStoreError>;
}
