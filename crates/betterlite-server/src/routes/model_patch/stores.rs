use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::{Future, ready};

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_core::cost::completion::lookup::CatalogLookup;
use betterlite_db::auxiliary_repository::repository::{PrismaClient, TableBinding as _};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::pinned::{WriterPinnedClient, pin_writer};
use betterlite_db::resource_repository::credential::{CredentialBinding, CredentialsRepository};
use betterlite_db::resource_repository::table::RowWrite;
use betterlite_db::resource_rows::credential::CredentialItem;
use betterlite_models::decisions::Json;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::price_lookup::{PriceLookup as _, PriceRecord};
use betterlite_models::tiered_pricing::Scalar;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_router::deployment_model_info::metadata::ModelMetadataSource;
use betterlite_server_management::access_group_models::postgres::PostgresModelGrants;
use betterlite_server_management::access_group_models::{
    ModelRename, sync_groups_for_renamed_model,
};
use betterlite_server_management::access_group_sync::cache::AccessGroupCache;
use betterlite_server_management::credential_store::{CredentialStore, CredentialStoreError};
use betterlite_server_management::model_allowlist_rename::cache::AllowlistCache;
use betterlite_server_management::model_allowlist_rename::postgres::PostgresAllowlists;
use betterlite_server_management::model_allowlist_rename::sync_renamed_model_allowlists;
use betterlite_server_management::model_patch::ports::{
    RenameRequest, RenameSync, RenameSyncError,
};
use betterlite_server_management::model_ptu_pricing::catalog::LoadedCatalog;

// The patch policy's credential lookup: the same table the credential routes write through.
pub(super) struct PostgresCredentials<'db> {
    pub(super) client: PrismaClient<'db>,
}

impl PostgresCredentials<'_> {
    // A just-created credential may still be missing from the replica when a model attaches it.
    fn repository(&self) -> CredentialsRepository<'_> {
        let mut client = self.client;
        let routing = client.routing(&[CredentialBinding::NAME]);
        if let WriterPinnedClient::Writer(pinned) = pin_writer(WriterPinnedClient::Routed(&routing))
        {
            client.reader = pinned.store;
        }
        CredentialsRepository::new(Some(client), redis_config_change_publisher(None))
    }
}

#[async_trait]
impl CredentialStore for PostgresCredentials<'_> {
    #[cfg_attr(test, mutants::skip)]
    async fn create(
        &self,
        credential: &CredentialItem,
        actor: Option<&str>,
    ) -> Result<(), CredentialStoreError> {
        let name = &credential.fields.base.credential_name;
        let repository = self.repository();
        let existing = repository
            .find_by_name(name)
            .await
            .map_err(|source| CredentialStoreError::Repository { source })?;
        if existing.is_some() {
            return Err(CredentialStoreError::Duplicate);
        }
        repository
            .create(RowWrite(credential_row(credential, actor)))
            .await
            .map_err(|source| CredentialStoreError::Repository { source })?;
        Ok(())
    }

    #[cfg_attr(test, mutants::skip)]
    async fn find_by_name(
        &self,
        credential_name: &str,
    ) -> Result<Option<CredentialItem>, CredentialStoreError> {
        self.repository()
            .find_by_name(credential_name)
            .await
            .map_err(|source| CredentialStoreError::Repository { source })
    }

    #[cfg_attr(test, mutants::skip)]
    async fn update(
        &self,
        credential_name: &str,
        credential: &CredentialItem,
        actor: Option<&str>,
    ) -> Result<(), CredentialStoreError> {
        self.repository()
            .update_by_name(credential_name, RowWrite(credential_row(credential, actor)))
            .await
            .map_err(|source| CredentialStoreError::Repository { source })?;
        Ok(())
    }

    #[cfg_attr(test, mutants::skip)]
    async fn delete(&self, credential_name: &str) -> Result<bool, CredentialStoreError> {
        let removed = self
            .repository()
            .delete_by_name(credential_name)
            .await
            .map_err(|source| CredentialStoreError::Repository { source })?;
        Ok(removed.is_some())
    }
}

#[cfg_attr(test, mutants::skip)]
fn credential_row(credential: &CredentialItem, actor: Option<&str>) -> BTreeMap<String, JsonData> {
    let mut record = BTreeMap::new();
    record.insert(
        "credential_name".to_owned(),
        JsonData::String(credential.fields.base.credential_name.clone()),
    );
    record.insert(
        "credential_info".to_owned(),
        JsonData::Object(credential.fields.base.credential_info.0.clone()),
    );
    record.insert(
        "credential_values".to_owned(),
        JsonData::Object(credential.fields.credential_values.0.clone()),
    );
    record.insert(
        "updated_by".to_owned(),
        actor.map_or(JsonData::Null, |id| JsonData::String(id.to_owned())),
    );
    record
}

// sync_access_groups_for_renamed_model then sync_model_allowlists_for_renamed_model, both over the writer.
pub(super) struct PostgresRename<'db> {
    pub(super) grants: PostgresModelGrants<'db>,
    pub(super) allowlists: PostgresAllowlists<'db>,
    pub(super) cache: NoRenameCache,
}

// The server-wide invalidation cache is not installed in ServerState yet; the writes stay as they are.
pub(super) struct NoRenameCache;

impl AccessGroupCache for NoRenameCache {
    #[cfg_attr(test, mutants::skip)]
    fn delete_access_group(
        &self,
        _access_group_id: &str,
    ) -> impl Future<Output = Result<(), InvalidationError>> + Send {
        ready(Ok(()))
    }
}

impl AllowlistCache for NoRenameCache {
    #[cfg_attr(test, mutants::skip)]
    fn evict_and_broadcast(
        &self,
        _cache_keys: &[String],
    ) -> impl Future<Output = Result<(), InvalidationError>> + Send {
        ready(Ok(()))
    }
}

#[async_trait]
impl RenameSync for PostgresRename<'_> {
    #[cfg_attr(test, mutants::skip)]
    async fn renamed(&self, request: &RenameRequest<'_>) -> Result<(), RenameSyncError> {
        let rename = ModelRename {
            model_id: request.model_id,
            old_name: request.old_name,
            new_name: request.new_name,
        };
        sync_groups_for_renamed_model(&self.grants, &self.cache, None, &rename).await?;
        sync_renamed_model_allowlists(&self.grants, &self.allowlists, &self.cache, None, &rename)
            .await?;
        Ok(())
    }
}

// _cost_map_entry and _loaded_catalog_entry over the shared price lookup.
pub(super) struct CostServiceCatalog<'db> {
    pub(super) lookup: Option<&'db CatalogLookup>,
}

impl ModelMetadataSource for CostServiceCatalog<'_> {
    type Error = Infallible;

    #[cfg_attr(test, mutants::skip)]
    fn get_model_info(
        &self,
        model: &str,
        _keys: &mut ModelCostKeys,
    ) -> impl Future<Output = Result<Option<JsonObject>, Infallible>> + Send {
        let record = self
            .lookup
            .and_then(|lookup| lookup.effective_model_info(model, None));
        ready(Ok(record.map(|entry| record_json(&entry))))
    }
}

impl LoadedCatalog for CostServiceCatalog<'_> {
    #[cfg_attr(test, mutants::skip)]
    fn entry(&self, key: &str) -> Option<JsonObject> {
        self.lookup
            .and_then(|lookup| lookup.raw_cost_map_entry(key))
            .map(|record| record_json(&record))
    }
}

// A price record as model_info's JSON. Array and object values keep no content in PriceRecord, so the fields are dropped.
#[cfg_attr(test, mutants::skip)]
fn record_json(record: &PriceRecord) -> JsonObject {
    record
        .iter()
        .filter_map(|(field, value)| scalar_json(value).map(|json| (field.clone(), json)))
        .collect()
}

#[cfg_attr(test, mutants::skip)]
fn scalar_json(value: &Scalar) -> Option<Json> {
    match value {
        Scalar::Null => Some(Json::Null),
        Scalar::Bool(flag) => Some(Json::Bool(*flag)),
        Scalar::Number(number) => Some(Json::Number(number.clone())),
        Scalar::Text(text) => Some(Json::Text(text.clone())),
        Scalar::Array(_) | Scalar::Object(_) => None,
    }
}

mod tests;
