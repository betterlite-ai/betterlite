use std::error::Error;

use betterlite_error::proxy_exception::ProxyException;
use thiserror::Error as ThisError;

use crate::api::api_boundaries::ApiLimitError;
use crate::api::executed_batch_input::row::batch_error;

use super::ports::{BatchStore, InputFileStorage, ManagedBatchFiles, ResultFileUploader};

#[derive(Debug, ThisError)]
pub enum ExecutedBatchRunnerError<StoreError, FilesError, StorageError, UploadError>
where
    StoreError: Error + 'static,
    FilesError: Error + 'static,
    StorageError: Error + 'static,
    UploadError: Error + 'static,
{
    #[error(transparent)]
    Proxy(#[from] Box<ProxyException>),
    #[error(transparent)]
    Limit(#[from] ApiLimitError),
    #[error("Batch {batch_id} is no longer stored")]
    MissingBatch { batch_id: String },
    #[error(transparent)]
    Store(StoreError),
    #[error(transparent)]
    Files(FilesError),
    #[error(transparent)]
    Download(StorageError),
    #[error(transparent)]
    Upload(UploadError),
    #[error("the batch value could not be encoded as JSON: {source}")]
    Encode {
        #[source]
        source: serde_json::Error,
    },
}

impl<StoreError, FilesError, StorageError, UploadError>
    ExecutedBatchRunnerError<StoreError, FilesError, StorageError, UploadError>
where
    StoreError: Error + 'static,
    FilesError: Error + 'static,
    StorageError: Error + 'static,
    UploadError: Error + 'static,
{
    // batch_error: a client mistake answers 4xx and everything else answers 500 through the same ProxyException
    #[must_use]
    pub fn rejected(status_code: i64, message: &str) -> Self {
        Self::Proxy(Box::new(batch_error(status_code, message)))
    }
}

pub type RunnerError<Store, Files, Storage, Uploader> = ExecutedBatchRunnerError<
    <Store as BatchStore>::Error,
    <Files as ManagedBatchFiles>::Error,
    <Storage as InputFileStorage>::Error,
    <Uploader as ResultFileUploader>::Error,
>;
