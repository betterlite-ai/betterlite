use betterlite_db::resource_repository::credential::CredentialError as RepositoryError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CredentialStoreError {
    #[error("a credential with this name already exists")]
    Duplicate,
    #[error("credential storage failed")]
    Repository {
        #[source]
        source: RepositoryError,
    },
}
