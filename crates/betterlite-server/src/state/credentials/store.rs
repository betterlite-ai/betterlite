use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::credentials::CredentialItem as ConfigCredential;
use betterlite_db::auxiliary_repository::repository::{PrismaClient, TableError};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_repository::credential::{CredentialError, CredentialsRepository};
use betterlite_db::resource_repository::table::{KeyFilter, RowWrite};
use betterlite_db::resource_rows::credential::CredentialItem;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_redis::config_sync::publish::PublishChange;
use betterlite_server_management::credential_store::{CredentialStore, CredentialStoreError};
use betterlite_server_management::db_row_decrypt::credentials::decrypt_credential;

pub(super) struct Store {
    pub(super) db: Arc<PostgresStore>,
    pub(super) availability: Availability,
    pub(super) publish: PublishChange<TableError>,
}

impl Store {
    fn repository(&self) -> CredentialsRepository<'_> {
        let client = PrismaClient {
            writer: &self.db,
            reader: &self.db,
            availability: &self.availability,
        };
        CredentialsRepository::new(Some(client), Arc::clone(&self.publish))
    }

    pub(super) async fn load(
        &self,
        cipher: &DbCipher,
    ) -> Result<Vec<ConfigCredential>, CredentialError> {
        let table = self.repository().table()?;
        let rows: Vec<ConfigCredential> = table.as_ref().find(KeyFilter::All).await?;
        Ok(rows
            .iter()
            .map(|row| decrypt_credential(row, cipher))
            .collect())
    }
}

fn write(item: &CredentialItem, actor: Option<&str>) -> RowWrite {
    let fields = &item.fields;
    RowWrite(BTreeMap::from([
        (
            "credential_name".to_owned(),
            JsonData::String(fields.base.credential_name.clone()),
        ),
        (
            "credential_values".to_owned(),
            JsonData::Object(fields.credential_values.0.clone()),
        ),
        (
            "credential_info".to_owned(),
            JsonData::Object(fields.base.credential_info.0.clone()),
        ),
        (
            "updated_by".to_owned(),
            actor.map_or(JsonData::Null, |id| JsonData::String(id.to_owned())),
        ),
    ]))
}

#[async_trait]
impl CredentialStore for Store {
    async fn create(
        &self,
        credential: &CredentialItem,
        actor: Option<&str>,
    ) -> Result<(), CredentialStoreError> {
        let mut data = write(credential, actor);
        data.0.insert(
            "created_by".to_owned(),
            actor.map_or(JsonData::Null, |id| JsonData::String(id.to_owned())),
        );
        // Let the unique index arbitrate concurrent creates before updating the registry.
        match self.repository().create(data).await {
            Ok(_) => Ok(()),
            Err(CredentialError::Table(TableError::Database(DbError::UniqueViolation {
                ..
            }))) => Err(CredentialStoreError::Duplicate),
            Err(source) => Err(CredentialStoreError::Repository { source }),
        }
    }

    async fn find_by_name(
        &self,
        credential_name: &str,
    ) -> Result<Option<CredentialItem>, CredentialStoreError> {
        self.repository()
            .find_by_name(credential_name)
            .await
            .map_err(|source| CredentialStoreError::Repository { source })
    }

    async fn update(
        &self,
        credential_name: &str,
        credential: &CredentialItem,
        actor: Option<&str>,
    ) -> Result<(), CredentialStoreError> {
        let changes = write(credential, actor);
        let saved = self
            .repository()
            .update_by_name(credential_name, changes)
            .await
            .map_err(|source| CredentialStoreError::Repository { source })?;
        // A concurrent delete must not leave the registry with a successful-looking patch.
        if saved.is_none() {
            return Err(CredentialStoreError::Repository {
                source: CredentialError::Table(TableError::MissingRow),
            });
        }
        Ok(())
    }

    async fn delete(&self, credential_name: &str) -> Result<bool, CredentialStoreError> {
        let row = self
            .repository()
            .delete_by_name(credential_name)
            .await
            .map_err(|source| CredentialStoreError::Repository { source })?;
        Ok(row.is_some())
    }
}
