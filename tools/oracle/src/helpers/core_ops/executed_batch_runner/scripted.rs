use std::collections::{BTreeMap, VecDeque};
use std::convert::Infallible;
use std::io::Error as IoError;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_core::api::executed_batch_runner::ports::{
    BatchStore, DownloadError, InputFileStorage, ManagedBatchFiles, ManagedBatchObject,
    ResultFileUploader, ResultUpload,
};
use betterlite_db::auxiliary_repository::batch::BatchUnchanged;
use betterlite_db::managed_resource_rows::files::{ManagedFileTable, ManagedObjectPurpose};
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::batches::records::{BatchObject, BatchStatus};

use super::Script;
use super::events::{Event, UnchangedEvent, UpdatedBefore, UploadedLine, UploadedResponse};

// The five dependencies one case scripts: whichever call the runner makes is recorded and answers from the script
pub(super) struct Scripted {
    content: String,
    wall: Mutex<VecDeque<f64>>,
    utc_now: DateTime<Utc>,
    unified_batch_id: String,
    batch: Mutex<Option<BatchObject>>,
    cas: Mutex<VecDeque<bool>>,
    answers: Mutex<VecDeque<Option<JsonObject>>>,
    uploads: Mutex<VecDeque<String>>,
    events: Mutex<Vec<Event>>,
}

impl Scripted {
    pub(super) fn new(script: &Script, utc_now: DateTime<Utc>) -> Self {
        Self {
            content: script.content.clone(),
            wall: Mutex::new(VecDeque::from(script.wall.clone())),
            utc_now,
            unified_batch_id: script.unified_batch_id.clone(),
            batch: Mutex::new(script.batch.clone()),
            cas: Mutex::new(VecDeque::from(script.cas.clone())),
            answers: Mutex::new(VecDeque::from(script.answers.clone())),
            uploads: Mutex::new(VecDeque::from(script.uploads.clone())),
            events: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn events(&self) -> Vec<Event> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn record(&self, event: Event) {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event);
    }

    fn stored_batch(&self) -> Option<BatchObject> {
        self.batch
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl BatchStore for Scripted {
    type Error = Infallible;

    async fn load_batch(&self, unified_batch_id: &str) -> Result<Option<BatchObject>, Infallible> {
        self.record(Event::LoadBatch {
            batch_id: unified_batch_id.to_owned(),
        });
        Ok(self.stored_batch())
    }

    async fn load_status(&self, unified_batch_id: &str) -> Result<Option<String>, Infallible> {
        self.record(Event::LoadStatus {
            batch_id: unified_batch_id.to_owned(),
        });
        let batch = self.stored_batch();
        Ok(batch
            .as_ref()
            .map(|stored| status_text(stored.status).to_owned()))
    }

    async fn compare_and_set(
        &self,
        batch: &BatchObject,
        unchanged: &BatchUnchanged,
        updated_by: Option<&str>,
    ) -> Result<bool, Infallible> {
        self.record(Event::CompareAndSet {
            unchanged: UnchangedEvent {
                status: unchanged.status.clone().unwrap_or_default(),
                updated_at: unchanged.updated_before.map(|bound| UpdatedBefore {
                    lt: bound.to_rfc3339(),
                }),
            },
            updated_by: updated_by.map(str::to_owned),
            batch: batch.clone(),
        });
        let accepted = self
            .cas
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .unwrap_or(false);
        if accepted {
            *self.batch.lock().unwrap_or_else(PoisonError::into_inner) = Some(batch.clone());
        }
        Ok(accepted)
    }

    async fn touch(
        &self,
        _unified_batch_id: &str,
        _updated_by: Option<&str>,
    ) -> Result<(), Infallible> {
        Ok(())
    }
}

#[async_trait]
impl ManagedBatchFiles for Scripted {
    type Error = Infallible;

    fn get_unified_batch_id(&self, batch_id: &str, model_id: &str) -> String {
        self.record(Event::UnifiedBatchId {
            batch_id: masked_batch_id(batch_id),
            model_id: model_id.to_owned(),
        });
        self.unified_batch_id.clone()
    }

    async fn get_unified_file_id(
        &self,
        unified_file_id: &str,
    ) -> Result<Option<ManagedFileTable>, Infallible> {
        self.record(Event::LoadFile {
            file_id: unified_file_id.to_owned(),
        });
        Ok(Some(ManagedFileTable {
            unified_file_id: unified_file_id.to_owned(),
            file_object: None,
            model_mappings: BTreeMap::new(),
            flat_model_file_ids: Vec::new(),
            created_by: None,
            team_id: None,
            updated_by: None,
            storage_backend: Some("litellm_db".to_owned()),
            storage_url: Some("s3://bucket/input.jsonl".to_owned()),
        }))
    }

    async fn store_unified_object_id(
        &self,
        object: ManagedBatchObject<'_>,
    ) -> Result<(), Infallible> {
        self.record(Event::Store {
            unified_object_id: object.unified_object_id.to_owned(),
            model_object_id: masked_batch_id(object.model_object_id),
            file_purpose: object.file_purpose,
            request_tags: object.request_tags.map(<[String]>::to_vec),
            user_id: object.principal.user_id.clone(),
        });
        *self.batch.lock().unwrap_or_else(PoisonError::into_inner) = Some(object.batch.clone());
        Ok(())
    }
}

#[async_trait]
impl InputFileStorage for Scripted {
    type Error = Infallible;

    async fn download(
        &self,
        _storage_backend: &str,
        storage_url: &str,
    ) -> Result<Vec<u8>, DownloadError<Infallible>> {
        self.record(Event::Download {
            storage_url: storage_url.to_owned(),
        });
        Ok(self.content.as_bytes().to_vec())
    }
}

#[async_trait]
impl ResultFileUploader for Scripted {
    type Error = IoError;

    async fn upload(&self, upload: ResultUpload<'_>) -> Result<String, IoError> {
        let lines = uploaded_lines(upload.content)?;
        self.record(Event::Upload {
            filename: masked_batch_id(upload.filename),
            target_storage: upload.target_storage.to_owned(),
            target_model_names: upload.target_model_names.to_vec(),
            lines,
            user_id: upload.principal.user_id.clone(),
        });
        Ok(self
            .uploads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .unwrap_or_default())
    }
}

use self::runner::{masked_batch_id, status_text, uploaded_lines};

mod runner;
