use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::credentials::CredentialItem as ConfigCredential;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::errors::is_unique_violation;
use betterlite_db::resource_repository::credential::{CredentialError, CredentialsRepository};
use betterlite_db::resource_repository::table::{KeyFilter, RowWrite};
use betterlite_db::resource_rows::credential::CredentialItem;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_redis::config_sync::publish::PublishChange;
use betterlite_server_management::credential_store::{CredentialStore, CredentialStoreError};

use crate::credentials::encryption::decrypt_credential_values;

pub(super) struct Store {
    pub(super) stores: RoutedStores,
    pub(super) publish: PublishChange<TableError>,
}

impl Store {
    pub(super) async fn load(
        &self,
        cipher: &DbCipher,
    ) -> Result<Vec<ConfigCredential>, CredentialError> {
        let table =
            CredentialsRepository::new(Some(self.stores.client()), Arc::clone(&self.publish))
                .table()?;
        let rows: Vec<CredentialItem> = table.as_ref().find(KeyFilter::All).await?;
        Ok(rows
            .iter()
            .map(|row| decrypt_credential_values(cipher, row))
            .collect())
    }
}

// create stamps created_by and updated_by with the caller, update only updated_by
fn write(item: &CredentialItem, actor: Option<&str>, actor_columns: &[&str]) -> RowWrite {
    let fields = &item.fields;
    let mut row = BTreeMap::from([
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
    ]);
    for column in actor_columns {
        row.insert(
            (*column).to_owned(),
            actor.map_or(JsonData::Null, |id| JsonData::String(id.to_owned())),
        );
    }
    RowWrite(row)
}

#[async_trait]
impl CredentialStore for Store {
    async fn create(
        &self,
        credential: &CredentialItem,
        actor: Option<&str>,
    ) -> Result<(), CredentialStoreError> {
        let repository =
            CredentialsRepository::new(Some(self.stores.client()), Arc::clone(&self.publish));
        let data = write(credential, actor, &["created_by", "updated_by"]);
        // Let the unique index arbitrate concurrent creates before updating the registry.
        match repository.create(data).await {
            Ok(_) => Ok(()),
            Err(CredentialError::Table(TableError::Database(error)))
                if is_unique_violation(&error) =>
            {
                Err(CredentialStoreError::Duplicate)
            }
            Err(source) => Err(CredentialStoreError::Repository { source }),
        }
    }

    async fn find_by_name(
        &self,
        credential_name: &str,
    ) -> Result<Option<CredentialItem>, CredentialStoreError> {
        CredentialsRepository::new(Some(self.stores.client()), Arc::clone(&self.publish))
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
        let changes = write(credential, actor, &["updated_by"]);
        let saved =
            CredentialsRepository::new(Some(self.stores.client()), Arc::clone(&self.publish))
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
        let row = CredentialsRepository::new(Some(self.stores.client()), Arc::clone(&self.publish))
            .delete_by_name(credential_name)
            .await
            .map_err(|source| CredentialStoreError::Repository { source })?;
        Ok(row.is_some())
    }
}
