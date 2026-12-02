use std::error::Error;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use betterlite_db::auxiliary_repository::batch::{
    BatchUnchanged, BatchWrite, ManagedBatchRepository,
};
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::managed_resource_rows::files::{ManagedFileTable, ManagedObjectPurpose};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::batches::records::BatchObject;
use betterlite_openai::files::records::FilesPurpose;
use chrono::{DateTime, Utc};
use serde::Serialize;
use uuid::Uuid;

use crate::api::executed_batch_input::parse::BatchEndpoint;
use crate::api::executed_batch_input::row::RowFailure;
use crate::api::request_principal_metadata::PrincipalFacts;

use super::records::status_name;

// B726's managed-object repository, narrowed to the four calls this runner makes
#[async_trait]
pub trait BatchStore: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    async fn load_batch(&self, unified_batch_id: &str) -> Result<Option<BatchObject>, Self::Error>;
    async fn load_status(&self, unified_batch_id: &str) -> Result<Option<String>, Self::Error>;
    async fn compare_and_set(
        &self,
        batch: &BatchObject,
        unchanged: &BatchUnchanged,
        updated_by: Option<&str>,
    ) -> Result<bool, Self::Error>;
    async fn touch(
        &self,
        unified_batch_id: &str,
        updated_by: Option<&str>,
    ) -> Result<(), Self::Error>;
}

// the comparison keeps the status and, for a stale take-over, the last beat the row may carry
fn stored_batch(batch: &BatchObject) -> Result<BatchWrite, TableError> {
    let file_object = serde_json::to_string(batch).map_err(TableError::Row)?;
    Ok(BatchWrite {
        id: batch.id.clone(),
        status: status_name(batch.status).to_owned(),
        file_object,
    })
}

#[async_trait]
impl BatchStore for ManagedBatchRepository<'_> {
    type Error = TableError;

    async fn load_batch(&self, unified_batch_id: &str) -> Result<Option<BatchObject>, TableError> {
        ManagedBatchRepository::load_batch(self, unified_batch_id).await
    }

    async fn load_status(&self, unified_batch_id: &str) -> Result<Option<String>, TableError> {
        ManagedBatchRepository::load_status(self, unified_batch_id).await
    }

    async fn compare_and_set(
        &self,
        batch: &BatchObject,
        unchanged: &BatchUnchanged,
        updated_by: Option<&str>,
    ) -> Result<bool, TableError> {
        let write = stored_batch(batch)?;
        ManagedBatchRepository::compare_and_set(self, &write, unchanged, updated_by).await
    }

    async fn touch(
        &self,
        unified_batch_id: &str,
        updated_by: Option<&str>,
    ) -> Result<(), TableError> {
        ManagedBatchRepository::touch(self, unified_batch_id, updated_by).await
    }
}

// store_unified_object_id: the managed-files table keeps the batch row, its owning model id and the caller's tags
pub struct ManagedBatchObject<'batch> {
    pub unified_object_id: &'batch str,
    pub batch: &'batch BatchObject,
    pub model_object_id: &'batch str,
    pub file_purpose: ManagedObjectPurpose,
    pub principal: &'batch PrincipalFacts,
    pub request_tags: Option<&'batch [String]>,
    pub persist_attribution: bool,
    pub batch_processed: bool,
}

#[async_trait]
pub trait ManagedBatchFiles: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    fn get_unified_batch_id(&self, batch_id: &str, model_id: &str) -> String;
    async fn get_unified_file_id(
        &self,
        unified_file_id: &str,
    ) -> Result<Option<ManagedFileTable>, Self::Error>;
    async fn store_unified_object_id(
        &self,
        object: ManagedBatchObject<'_>,
    ) -> Result<(), Self::Error>;
}

// The source separates a ValueError the backend raises (a 400 for the caller) from every other failure
#[derive(Debug, thiserror::Error)]
pub enum DownloadError<StorageError>
where
    StorageError: Error + 'static,
{
    #[error("{message}")]
    Refused { message: String },
    #[error(transparent)]
    Storage(StorageError),
}

#[async_trait]
pub trait InputFileStorage: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    async fn download(
        &self,
        storage_backend: &str,
        storage_url: &str,
    ) -> Result<Vec<u8>, DownloadError<Self::Error>>;
}

// file_data, target_storage, target_model_names, purpose and the key dict the storage service takes
pub struct ResultUpload<'batch> {
    pub filename: &'batch str,
    pub content: &'batch [u8],
    pub content_type: &'batch str,
    pub target_storage: &'batch str,
    pub target_model_names: &'batch [String],
    pub purpose: FilesPurpose,
    pub principal: &'batch PrincipalFacts,
}

#[async_trait]
pub trait ResultFileUploader: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    async fn upload(&self, upload: ResultUpload<'_>) -> Result<String, Self::Error>;
}

// _ROUTER_METHODS: each executed endpoint names one router method, and the name is what a caller observes
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum RouterMethod {
    #[serde(rename = "acompletion")]
    Completion,
    #[serde(rename = "atext_completion")]
    TextCompletion,
    #[serde(rename = "aembedding")]
    Embedding,
    #[serde(rename = "aresponses")]
    Responses,
}

impl RouterMethod {
    // _ROUTER_METHODS: each executed endpoint reaches one router callable
    #[must_use]
    pub const fn for_endpoint(endpoint: BatchEndpoint) -> Self {
        match endpoint {
            BatchEndpoint::ChatCompletions => Self::Completion,
            BatchEndpoint::Completions => Self::TextCompletion,
            BatchEndpoint::Embeddings => Self::Embedding,
            BatchEndpoint::Responses => Self::Responses,
        }
    }
}

#[async_trait]
pub trait BatchRouter: Send + Sync {
    fn model_ids(&self, model_name: &str) -> Vec<String>;
    // _body_rejection: is_request_body_safe with this deployment's settings and the executed model
    fn reject_body(&self, body: &JsonObject, model: &str) -> Option<String>;
    fn supports(&self, method: RouterMethod) -> bool;
    async fn dispatch(&self, method: RouterMethod, params: &JsonObject)
    -> Result<Json, RowFailure>;
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WallTime {
    pub seconds: f64,
    pub whole_seconds: i64,
}

// time.time, int(time.time()), datetime.now(timezone.utc) and time.monotonic, each one read where the source reads it
pub trait RunnerClock: Send + Sync {
    fn wall_time(&self) -> WallTime;
    fn utc_now(&self) -> DateTime<Utc>;
    fn monotonic_seconds(&self) -> f64;
}

#[derive(Debug)]
pub struct SystemClock {
    started: Instant,
}

impl SystemClock {
    #[must_use]
    pub fn new() -> Self {
        Self {
            started: Instant::now(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl RunnerClock for SystemClock {
    fn wall_time(&self) -> WallTime {
        let instant = Utc::now();
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |elapsed| elapsed.as_secs_f64());
        WallTime {
            seconds,
            whole_seconds: instant.timestamp(),
        }
    }

    fn utc_now(&self) -> DateTime<Utc> {
        Utc::now()
    }

    fn monotonic_seconds(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }
}

// uuid4().hex for the llm batch id; the result-line ids stay B1048's
pub trait IdSource: Send + Sync {
    fn next_hex(&self) -> String;
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RandomIds;

impl IdSource for RandomIds {
    fn next_hex(&self) -> String {
        Uuid::new_v4().simple().to_string()
    }
}

pub struct BatchCreated<'name> {
    pub model: &'name str,
    pub provider: &'name str,
    pub user: &'name str,
    pub user_email: &'name str,
    pub key_alias: &'name str,
}

// PrometheusLogger.record_managed_batch_created, skipped when no logger instance exists
pub trait BatchMetrics: Send + Sync {
    fn record_batch_created(&self, created: BatchCreated<'_>);
}

#[cfg(test)]
mod tests;
