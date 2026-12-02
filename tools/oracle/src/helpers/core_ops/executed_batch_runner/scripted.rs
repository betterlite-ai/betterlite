use std::collections::{BTreeMap, VecDeque};
use std::convert::Infallible;
use std::io::Error as IoError;
use std::sync::{Mutex, PoisonError};
use std::time::Duration as StdDuration;

use async_trait::async_trait;
use betterlite_core::api::executed_batch_input::row::RowFailure;
use betterlite_core::api::executed_batch_runner::ports::{
    BatchCreated, BatchMetrics, BatchRouter, BatchStore, DownloadError, IdSource, InputFileStorage,
    ManagedBatchFiles, ManagedBatchObject, ResultFileUploader, ResultUpload, RouterMethod,
    RunnerClock, WallTime,
};
use betterlite_db::auxiliary_repository::batch::BatchUnchanged;
use betterlite_db::managed_resource_rows::files::{ManagedFileTable, ManagedObjectPurpose};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::batches::records::{BatchObject, BatchStatus};
use chrono::{DateTime, Utc};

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

#[async_trait]
impl BatchRouter for Scripted {
    fn model_ids(&self, model_name: &str) -> Vec<String> {
        self.record(Event::ModelIds {
            model_name: model_name.to_owned(),
        });
        Vec::new()
    }

    fn reject_body(&self, _body: &JsonObject, _model: &str) -> Option<String> {
        None
    }

    fn supports(&self, method: RouterMethod) -> bool {
        match method {
            RouterMethod::Completion | RouterMethod::Embedding => true,
            RouterMethod::TextCompletion | RouterMethod::Responses => false,
        }
    }

    async fn dispatch(
        &self,
        method: RouterMethod,
        params: &JsonObject,
    ) -> Result<Json, RowFailure> {
        self.record(Event::Router {
            method,
            params: params.clone(),
        });
        let answer = self
            .answers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .flatten();
        let Some(body) = answer else {
            return Err(RowFailure {
                status_code: None,
                error_type: "RuntimeError".to_owned(),
                message: "the provider refused this row".to_owned(),
            });
        };
        Ok(Json::Object(body))
    }
}

impl RunnerClock for Scripted {
    fn wall_time(&self) -> WallTime {
        let seconds = {
            let mut wall = self.wall.lock().unwrap_or_else(PoisonError::into_inner);
            if wall.len() > 1 {
                wall.pop_front().unwrap_or(0.0)
            } else {
                wall.front().copied().unwrap_or(0.0)
            }
        };
        let duration = StdDuration::try_from_secs_f64(seconds).unwrap_or(StdDuration::ZERO);
        WallTime {
            seconds,
            whole_seconds: i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),
        }
    }

    fn utc_now(&self) -> DateTime<Utc> {
        self.utc_now
    }

    fn monotonic_seconds(&self) -> f64 {
        0.0
    }
}

impl BatchMetrics for Scripted {
    fn record_batch_created(&self, _created: BatchCreated<'_>) {}
}

impl IdSource for Scripted {
    fn next_hex(&self) -> String {
        "0123456789abcdef0123456789abcdef".to_owned()
    }
}

// the batch ids the runner mints are random, so every litellm_batch_<32 hex> becomes one placeholder
fn masked_batch_id(identifier: &str) -> String {
    const PREFIX: &str = "litellm_batch_";
    let mut masked = String::with_capacity(identifier.len());
    let mut rest = identifier;
    while let Some(at) = rest.find(PREFIX) {
        masked.push_str(rest.get(..at).unwrap_or_default());
        let after = rest
            .get(at.saturating_add(PREFIX.len())..)
            .unwrap_or_default();
        let hex_length = after
            .bytes()
            .take_while(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
            .count();
        if hex_length >= 32 {
            masked.push_str("litellm_batch_<hex>");
            rest = after.get(32..).unwrap_or_default();
        } else {
            masked.push_str(PREFIX);
            rest = after;
        }
    }
    masked.push_str(rest);
    masked
}

// the result-line ids are uuid4().hex[:24], so the prefix stays and the 24 hex characters become one placeholder
fn masked_result_id(identifier: &str) -> String {
    if identifier.starts_with("batch_req_") {
        "batch_req_<hex>".to_owned()
    } else if identifier.starts_with("req_") {
        "req_<hex>".to_owned()
    } else {
        identifier.to_owned()
    }
}

// one uploaded JSONL line with its minted ids read back and masked
fn masked_line(line: UploadedLine) -> UploadedLine {
    UploadedLine {
        id: masked_result_id(&line.id),
        custom_id: line.custom_id,
        response: line.response.map(|response| UploadedResponse {
            status_code: response.status_code,
            request_id: masked_result_id(&response.request_id),
            body: response.body,
        }),
        error: line.error,
    }
}

fn uploaded_lines(content: &[u8]) -> Result<Vec<UploadedLine>, IoError> {
    let mut lines = Vec::new();
    for raw in content.split(|byte| *byte == b'\n') {
        if raw.is_empty() {
            continue;
        }
        let line = serde_json::from_slice::<UploadedLine>(raw).map_err(IoError::other)?;
        lines.push(masked_line(line));
    }
    Ok(lines)
}

const fn status_text(status: BatchStatus) -> &'static str {
    match status {
        BatchStatus::Validating => "validating",
        BatchStatus::Failed => "failed",
        BatchStatus::InProgress => "in_progress",
        BatchStatus::Finalizing => "finalizing",
        BatchStatus::Completed => "completed",
        BatchStatus::Expired => "expired",
        BatchStatus::Cancelling => "cancelling",
        BatchStatus::Cancelled => "cancelled",
    }
}
