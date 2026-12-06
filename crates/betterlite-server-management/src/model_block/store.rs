use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use betterlite_db::identity_rows::Payload;
use betterlite_db::resource_repository::model::ModelRepository;
use betterlite_db::resource_repository::table::{KeyFilter, RowWrite};
use betterlite_db::resource_rows::model::{ModelFields, ProxyModelTable};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_redis::config_sync::table_actions::TableActions as _;
use chrono::NaiveDateTime;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("{0}")]
    Database(String),
    #[error("the model row is gone before its blocked flag could be written")]
    MissingRow,
    #[error("the stored model row could not be decoded: {0}")]
    Row(String),
}

// _ProxyModelTable.find_unique/update as _set_model_blocked_status uses them: the row as LiteLLM's row dump, or a store failure.
#[async_trait]
pub trait ModelBlockStore: Send + Sync {
    fn connected(&self) -> bool;

    async fn find_row(&self, model_id: &str) -> Result<Option<JsonObject>, StoreError>;

    async fn update_blocked(
        &self,
        model_id: &str,
        blocked: bool,
        updated_by: &str,
        updated_at: &str,
    ) -> Result<JsonObject, StoreError>;
}

// ModelRepository(prisma_client).table: the production store over the proxy model table.
pub struct RepositoryStore<'repository, 'db> {
    repository: &'repository ModelRepository<'db>,
}

impl<'repository, 'db> From<&'repository ModelRepository<'db>>
    for RepositoryStore<'repository, 'db>
{
    fn from(repository: &'repository ModelRepository<'db>) -> Self {
        Self { repository }
    }
}

#[async_trait]
impl ModelBlockStore for RepositoryStore<'_, '_> {
    // prisma_client is None, the first gate the endpoint checks
    fn connected(&self) -> bool {
        self.repository.prisma_client().is_ok()
    }

    async fn find_row(&self, model_id: &str) -> Result<Option<JsonObject>, StoreError> {
        let table = self
            .repository
            .table()
            .map_err(|error| StoreError::Database(error.to_string()))?;
        let rows: Vec<ProxyModelTable> = table
            .as_ref()
            .find(KeyFilter::Equal(model_id))
            .await
            .map_err(|error| StoreError::Database(error.to_string()))?;
        Ok(rows.into_iter().next().map(row_object))
    }

    async fn update_blocked(
        &self,
        model_id: &str,
        blocked: bool,
        updated_by: &str,
        updated_at: &str,
    ) -> Result<JsonObject, StoreError> {
        let mut data = BTreeMap::new();
        data.insert("blocked".to_owned(), JsonData::Bool(blocked));
        data.insert(
            "updated_by".to_owned(),
            JsonData::String(updated_by.to_owned()),
        );
        data.insert(
            "updated_at".to_owned(),
            JsonData::String(updated_at.to_owned()),
        );
        let table = self
            .repository
            .table()
            .map_err(|error| StoreError::Database(error.to_string()))?;
        let updated = table
            .update(RowWrite(data), model_id.to_owned())
            .await
            .map_err(|error| StoreError::Database(error.to_string()))?;
        let Some(row) = updated else {
            return Err(StoreError::MissingRow);
        };
        ProxyModelTable::try_from(row)
            .map(row_object)
            .map_err(|source| StoreError::Row(source.to_string()))
    }
}

// LiteLLM's row dump: every column of LiteLLM_ProxyModelTable, nulls included, as FastAPI serializes the pydantic row.
fn row_object(row: ProxyModelTable) -> JsonObject {
    let ModelFields {
        model_id,
        model_name,
        litellm_params,
        model_info,
        blocked,
        created_at,
        created_by,
        updated_at,
        updated_by,
    } = row.fields;
    let mut object = JsonObject::new();
    object.insert("model_id".to_owned(), Json::Text(model_id));
    object.insert("model_name".to_owned(), Json::Text(model_name));
    object.insert("litellm_params".to_owned(), payload_json(&litellm_params));
    object.insert(
        "model_info".to_owned(),
        model_info.as_ref().map_or(Json::Null, payload_json),
    );
    object.insert("blocked".to_owned(), Json::Bool(blocked));
    object.insert(
        "created_at".to_owned(),
        created_at.map_or(Json::Null, timestamp_json),
    );
    object.insert(
        "created_by".to_owned(),
        created_by.map_or(Json::Null, Json::Text),
    );
    object.insert(
        "updated_at".to_owned(),
        updated_at.map_or(Json::Null, timestamp_json),
    );
    object.insert(
        "updated_by".to_owned(),
        updated_by.map_or(Json::Null, Json::Text),
    );
    object
}

fn payload_json(payload: &Payload) -> Json {
    let mut object = JsonObject::new();
    for (name, value) in &payload.0 {
        object.insert(name.clone(), json_data(value));
    }
    Json::Object(object)
}

fn json_data(value: &JsonData) -> Json {
    match value {
        JsonData::Null => Json::Null,
        JsonData::Bool(flag) => Json::Bool(*flag),
        JsonData::Number(number) => Json::Number(number.clone()),
        JsonData::String(text) => Json::Text(text.clone()),
        JsonData::Array(items) => Json::List(items.iter().map(json_data).collect()),
        JsonData::Object(fields) => Json::Object(
            fields
                .iter()
                .map(|(name, value)| (name.clone(), json_data(value)))
                .collect(),
        ),
    }
}

// Python's isoformat: a T separator, six fraction digits only when microseconds are nonzero, and the offset with its colon when aware.
fn timestamp_json(value: Timestamp) -> Json {
    match value {
        Timestamp::Aware(aware) => {
            let text = format!("{}{}", isoformat(aware.naive_local()), aware.offset());
            Json::Text(text)
        }
        Timestamp::Naive(naive) => Json::Text(isoformat(naive)),
    }
}

fn isoformat(time: NaiveDateTime) -> String {
    if time.and_utc().timestamp_subsec_micros() == 0 {
        time.format("%Y-%m-%dT%H:%M:%S").to_string()
    } else {
        time.format("%Y-%m-%dT%H:%M:%S%.6f").to_string()
    }
}

mod tests;
