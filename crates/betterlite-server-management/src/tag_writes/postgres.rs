use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::auxiliary_repository::repository::{
    PrismaClient, PrismaTableRepository, TableBinding, TableError,
};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_repository::model::ProxyModelBinding;
use betterlite_db::resource_repository::table::{
    KeyFilter, ResourceActions, ResourceBinding, RowWrite,
};
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_redis::config_sync::table_actions::{ConfigSyncTableActions, TableActions as _};
use serde::Deserialize;

use crate::tag_writes::error::TagWriteError;
use crate::tag_writes::ports::TagStore;
use crate::tag_writes::records::TagRecord;

// LiteLLM_TagTable through B725/B726: the tag name is the key and the row has no generated id.
pub struct TagBinding;

impl TableBinding for TagBinding {
    const NAME: &'static str = "litellm_tagtable";
    const TABLE: &'static str = "LiteLLM_TagTable";
}

impl ResourceBinding for TagBinding {
    const KEY: &'static str = "tag_name";
    const ID: Option<&'static str> = None;
    const UPDATED_AT: Option<&'static str> = Some("updated_at");
    type Create = RowWrite;
    type Update = RowWrite;
}

#[derive(Debug, Deserialize)]
struct ModelNameRow {
    model_id: String,
    model_name: String,
}

#[derive(Debug, Deserialize)]
struct ModelParamsRow {
    litellm_params: JsonData,
}

pub struct PostgresTagStore {
    store: Arc<PostgresStore>,
    availability: Availability,
}

impl PostgresTagStore {
    #[must_use]
    pub fn new(store: Arc<PostgresStore>) -> Self {
        Self {
            store,
            availability: Availability::default(),
        }
    }

    fn prisma(&self) -> PrismaClient<'_> {
        PrismaClient {
            writer: self.store.as_ref(),
            reader: self.store.as_ref(),
            availability: &self.availability,
        }
    }

    // Both tables come through B725/B726; the binding names the table and its key.
    fn table<B>(
        &self,
        binding: B,
    ) -> Result<ConfigSyncTableActions<ResourceActions<'_, B>>, TagWriteError>
    where
        B: ResourceBinding + Send + Sync,
    {
        PrismaTableRepository::<B>::new(
            Some(self.prisma()),
            redis_config_change_publisher(None),
            binding,
        )
        .table(ResourceActions::<B>::new)
        .map_err(|source| database_error(&source))
    }
}

fn database_error(source: &DbError) -> TagWriteError {
    TagWriteError {
        detail: source.to_string(),
    }
}

fn table_failure(source: &TableError) -> TagWriteError {
    TagWriteError {
        detail: source.to_string(),
    }
}

fn encode_failure(source: &serde_json::Error) -> TagWriteError {
    TagWriteError {
        detail: source.to_string(),
    }
}

fn row_record(row: &JsonData) -> Result<TagRecord, TagWriteError> {
    let text = serde_json::to_string(row).map_err(|source| encode_failure(&source))?;
    let record: TagRecord =
        serde_json::from_str(&text).map_err(|source| encode_failure(&source))?;
    Ok(record)
}

#[async_trait]
impl TagStore for PostgresTagStore {
    async fn find_tag(&self, name: &str) -> Result<Option<TagRecord>, TagWriteError> {
        self.table(TagBinding)?
            .actions
            .find::<TagRecord>(KeyFilter::Equal(name))
            .await
            .map_err(|source| table_failure(&source))
            .map(|mut rows| rows.pop())
    }

    async fn create_tag(
        &self,
        data: BTreeMap<String, JsonData>,
    ) -> Result<TagRecord, TagWriteError> {
        row_record(
            &self
                .table(TagBinding)?
                .create(RowWrite(data))
                .await
                .map_err(|source| table_failure(&source))?,
        )
    }

    async fn update_tag(
        &self,
        name: &str,
        data: BTreeMap<String, JsonData>,
    ) -> Result<Option<TagRecord>, TagWriteError> {
        let table = self.table(TagBinding)?;
        let Some(row) = table
            .update(RowWrite(data), name.to_owned())
            .await
            .map_err(|source| table_failure(&source))?
        else {
            return Ok(None);
        };
        row_record(&row).map(Some)
    }

    async fn delete_tag(&self, name: &str) -> Result<bool, TagWriteError> {
        let table = self.table(TagBinding)?;
        let deleted = table
            .delete(name.to_owned())
            .await
            .map_err(|source| table_failure(&source))?;
        Ok(deleted.is_some())
    }

    async fn model_names(
        &self,
        model_ids: &[String],
    ) -> Result<BTreeMap<String, String>, TagWriteError> {
        let mut names = BTreeMap::new();
        if model_ids.is_empty() {
            return Ok(names);
        }
        let table = self.table(ProxyModelBinding)?;
        for model_id in model_ids {
            let rows = table
                .actions
                .find_by::<ModelNameRow>("model_id", model_id)
                .await
                .map_err(|source| table_failure(&source))?;
            for row in rows {
                names.insert(row.model_id, row.model_name);
            }
        }
        Ok(names)
    }

    async fn model_params(&self, model_id: &str) -> Result<Option<JsonData>, TagWriteError> {
        let table = self.table(ProxyModelBinding)?;
        let row = table
            .actions
            .find::<ModelParamsRow>(KeyFilter::Equal(model_id))
            .await
            .map_err(|source| table_failure(&source))?
            .into_iter()
            .next();
        Ok(row.map(|found| found.litellm_params))
    }

    async fn store_model_params(
        &self,
        model_id: &str,
        params: JsonData,
    ) -> Result<(), TagWriteError> {
        let table = self.table(ProxyModelBinding)?;
        let mut data = BTreeMap::new();
        data.insert(String::from("litellm_params"), params);
        let updated = table
            .update(RowWrite(data), model_id.to_owned())
            .await
            .map_err(|source| table_failure(&source))?;
        if updated.is_none() {
            return Err(TagWriteError {
                detail: format!("Model {model_id} not found in database"),
            });
        }
        Ok(())
    }
}
