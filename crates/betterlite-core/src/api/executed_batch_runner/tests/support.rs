#![cfg(test)]

use std::collections::{BTreeMap, VecDeque};
use std::future::pending;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_db::auxiliary_repository::batch::BatchUnchanged;
use betterlite_db::managed_resource_rows::files::{ManagedFileTable, ManagedObjectPurpose};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::batch_records::LiteLLMBatchCreateRequest;
use betterlite_openai::batches::records::{
    BatchEndpoint, BatchObject, BatchObjectKind, BatchStatus, RequestCounts,
};
use betterlite_openai::files::records::FilesPurpose;
use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use num_traits::ToPrimitive as _;
use serde::Deserialize;
use tokio::time::sleep;

use crate::api::api_boundaries::ApiLimits;
use crate::api::executed_batch_input::row::RowFailure;
use crate::api::executed_batch_runner::error::RunnerError;
use crate::api::executed_batch_runner::ports::{
    BatchCreated, BatchMetrics, BatchRouter, BatchStore, DownloadError, IdSource, InputFileStorage,
    ManagedBatchFiles, ManagedBatchObject, ResultFileUploader, ResultUpload, RouterMethod,
    RunnerClock, WallTime,
};
use crate::api::executed_batch_runner::runner::{ExecutedBatchRunner, RunnerDependencies};
use crate::api::executed_batch_runner::{
    CreateExecutedBatch, CreatedBatch, ExecutedBatchRunnerInput, ExecutedBatchRunnerResult,
    ExecutedBatchRunnerSettings,
};
use crate::api::request_principal_metadata::PrincipalFacts;

pub(crate) fn settings(
    concurrency: usize,
    completion_window_seconds: u32,
) -> ExecutedBatchRunnerSettings {
    ExecutedBatchRunnerSettings {
        concurrency,
        heartbeat: Duration::from_secs(30),
        completion_window_seconds,
    }
}

pub(crate) fn input_lines(ids: &[&str]) -> Vec<u8> {
    let mut content = String::new();
    for id in ids {
        let line = format!(
            r#"{{"custom_id":"{id}","method":"POST","url":"/v1/chat/completions","body":{{"messages":[{{"role":"user","content":"hi"}}]}}}}"#
        );
        content.push_str(&line);
        content.push('\n');
    }
    content.into_bytes()
}

pub(crate) fn answer_body(label: &str) -> JsonObject {
    serde_json::from_str(&format!(
        r#"{{"id":"{label}","object":"chat.completion","choices":[]}}"#
    ))
    .unwrap()
}

pub(crate) fn create_input(model: &str, tags: Option<Vec<String>>) -> CreateExecutedBatch {
    CreateExecutedBatch {
        request: LiteLLMBatchCreateRequest {
            completion_window: None,
            endpoint: Some(BatchEndpoint::ChatCompletions),
            input_file_id: Some("file-input".to_owned()),
            metadata: Some(IndexMap::from([("trace".to_owned(), "t1".to_owned())])),
            output_expires_after: None,
            extra_headers: None,
            extra_body: None,
            timeout: None,
            model: None,
            disable_fallbacks: None,
        },
        input_file_id: "file-input".to_owned(),
        model: model.to_owned(),
        provider: "openai".to_owned(),
        principal: PrincipalFacts::default(),
        request_tags: tags,
    }
}

pub(crate) fn batch_object(id: &str, status: BatchStatus) -> BatchObject {
    BatchObject {
        id: id.to_owned(),
        completion_window: "24h".to_owned(),
        created_at: 900,
        endpoint: "/v1/chat/completions".to_owned(),
        input_file_id: "file-input".to_owned(),
        object: BatchObjectKind::Batch,
        status,
        cancelled_at: None,
        cancelling_at: None,
        completed_at: None,
        error_file_id: None,
        errors: None,
        expired_at: None,
        expires_at: Some(87_300),
        failed_at: None,
        finalizing_at: None,
        in_progress_at: None,
        metadata: None,
        model: Some("gpt-4o".to_owned()),
        output_file_id: None,
        request_counts: Some(RequestCounts {
            completed: 0,
            failed: 0,
            total: 2,
        }),
        usage: None,
        provider_fields: <_>::default(),
    }
}

pub(crate) fn managed_file(backend: Option<&str>, url: Option<&str>) -> ManagedFileTable {
    ManagedFileTable {
        unified_file_id: "file-input".to_owned(),
        file_object: None,
        model_mappings: BTreeMap::new(),
        flat_model_file_ids: Vec::new(),
        created_by: None,
        team_id: None,
        updated_by: None,
        storage_backend: backend.map(str::to_owned),
        storage_url: url.map(str::to_owned),
    }
}

#[derive(Clone, Debug)]
pub(crate) struct StoredObject {
    pub unified_object_id: String,
    pub model_object_id: String,
    pub purpose: ManagedObjectPurpose,
    pub request_tags: Option<Vec<String>>,
    pub persist_attribution: bool,
    pub batch_processed: bool,
    pub batch: BatchObject,
    pub user_id: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct CasCall {
    pub written: BatchObject,
    pub unchanged_status: Option<String>,
    pub unchanged_updated_before: Option<DateTime<Utc>>,
    pub updated_by: Option<String>,
}

#[derive(Debug, Default)]
pub(crate) struct TableState {
    pub batch: Option<BatchObject>,
    pub cas_calls: Vec<CasCall>,
    pub loads: usize,
    pub status_loads: usize,
    pub touches: Vec<Option<String>>,
    pub stored_objects: Vec<StoredObject>,
    pub file_queries: Vec<String>,
}

pub(crate) struct MemoryStore {
    table: Arc<Mutex<TableState>>,
    status_script: Mutex<VecDeque<String>>,
    status_errors: Mutex<VecDeque<String>>,
    cas_answers: Mutex<VecDeque<bool>>,
}

impl MemoryStore {
    pub(crate) fn new(table: Arc<Mutex<TableState>>) -> Self {
        Self {
            table,
            status_script: Mutex::new(VecDeque::new()),
            status_errors: Mutex::new(VecDeque::new()),
            cas_answers: Mutex::new(VecDeque::new()),
        }
    }

    pub(crate) fn set_batch(&self, batch: Option<BatchObject>) {
        self.table.lock().unwrap().batch = batch;
    }

    pub(crate) fn batch(&self) -> Option<BatchObject> {
        self.table.lock().unwrap().batch.clone()
    }

    pub(crate) fn script_statuses(&self, statuses: &[&str]) {
        self.status_script
            .lock()
            .unwrap()
            .extend(statuses.iter().copied().map(str::to_owned));
    }

    pub(crate) fn script_status_error(&self, message: &str) {
        self.status_errors
            .lock()
            .unwrap()
            .push_back(message.to_owned());
    }

    pub(crate) fn script_cas(&self, answers: &[bool]) {
        self.cas_answers
            .lock()
            .unwrap()
            .extend(answers.iter().copied());
    }

    pub(crate) fn cas_calls(&self) -> Vec<CasCall> {
        self.table.lock().unwrap().cas_calls.clone()
    }

    pub(crate) fn loads(&self) -> usize {
        self.table.lock().unwrap().loads
    }

    pub(crate) fn status_loads(&self) -> usize {
        self.table.lock().unwrap().status_loads
    }

    pub(crate) fn touches(&self) -> Vec<Option<String>> {
        self.table.lock().unwrap().touches.clone()
    }
}

fn status_text(status: BatchStatus) -> &'static str {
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

fn status_from_text(text: &str) -> BatchStatus {
    serde_json::from_str::<BatchStatus>(&format!("\"{text}\"")).unwrap()
}

#[async_trait]
impl BatchStore for MemoryStore {
    type Error = io::Error;

    async fn load_batch(&self, _unified_batch_id: &str) -> Result<Option<BatchObject>, io::Error> {
        let mut table = self.table.lock().unwrap();
        table.loads = table.loads.saturating_add(1);
        Ok(table.batch.clone())
    }

    async fn load_status(&self, _unified_batch_id: &str) -> Result<Option<String>, io::Error> {
        let error = self.status_errors.lock().unwrap().pop_front();
        if let Some(message) = error {
            return Err(io::Error::other(message));
        }
        let scripted = self.status_script.lock().unwrap().pop_front();
        let mut table = self.table.lock().unwrap();
        table.status_loads = table.status_loads.saturating_add(1);
        if let Some(text) = scripted
            && let Some(batch) = table.batch.as_mut()
        {
            batch.status = status_from_text(&text);
        }
        Ok(table
            .batch
            .as_ref()
            .map(|batch| status_text(batch.status).to_owned()))
    }

    async fn compare_and_set(
        &self,
        batch: &BatchObject,
        unchanged: &BatchUnchanged,
        updated_by: Option<&str>,
    ) -> Result<bool, io::Error> {
        let answer = self.cas_answers.lock().unwrap().pop_front().unwrap_or(true);
        let mut table = self.table.lock().unwrap();
        table.cas_calls.push(CasCall {
            written: batch.clone(),
            unchanged_status: unchanged.status.clone(),
            unchanged_updated_before: unchanged.updated_before,
            updated_by: updated_by.map(str::to_owned),
        });
        if answer {
            table.batch = Some(batch.clone());
        }
        drop(table);
        Ok(answer)
    }

    async fn touch(
        &self,
        _unified_batch_id: &str,
        updated_by: Option<&str>,
    ) -> Result<(), io::Error> {
        self.table
            .lock()
            .unwrap()
            .touches
            .push(updated_by.map(str::to_owned));
        Ok(())
    }
}

pub(crate) struct ScriptedFiles {
    pub(crate) table: Arc<Mutex<TableState>>,
    pub(crate) unified_batch_id: String,
    pub(crate) file: Mutex<Option<ManagedFileTable>>,
    pub(crate) unified_requests: Mutex<Vec<(String, String)>>,
}

impl ScriptedFiles {
    pub(crate) fn set_file(&self, file: Option<ManagedFileTable>) {
        *self.file.lock().unwrap() = file;
    }

    pub(crate) fn stored(&self) -> Vec<StoredObject> {
        self.table.lock().unwrap().stored_objects.clone()
    }

    pub(crate) fn file_queries(&self) -> Vec<String> {
        self.table.lock().unwrap().file_queries.clone()
    }

    pub(crate) fn unified_batch_requests(&self) -> Vec<(String, String)> {
        self.unified_requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl ManagedBatchFiles for ScriptedFiles {
    type Error = io::Error;

    fn get_unified_batch_id(&self, batch_id: &str, model_id: &str) -> String {
        self.unified_requests
            .lock()
            .unwrap()
            .push((batch_id.to_owned(), model_id.to_owned()));
        self.unified_batch_id.clone()
    }

    async fn get_unified_file_id(
        &self,
        unified_file_id: &str,
    ) -> Result<Option<ManagedFileTable>, io::Error> {
        self.table
            .lock()
            .unwrap()
            .file_queries
            .push(unified_file_id.to_owned());
        Ok(self.file.lock().unwrap().clone())
    }

    async fn store_unified_object_id(
        &self,
        object: ManagedBatchObject<'_>,
    ) -> Result<(), io::Error> {
        let mut table = self.table.lock().unwrap();
        table.stored_objects.push(StoredObject {
            unified_object_id: object.unified_object_id.to_owned(),
            model_object_id: object.model_object_id.to_owned(),
            purpose: object.file_purpose,
            request_tags: object.request_tags.map(<[String]>::to_vec),
            persist_attribution: object.persist_attribution,
            batch_processed: object.batch_processed,
            batch: object.batch.clone(),
            user_id: object.principal.user_id.clone(),
        });
        table.batch = Some(object.batch.clone());
        drop(table);
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub(crate) enum StorageAnswer {
    Content(Vec<u8>),
    Refused(String),
    Failed(String),
}

pub(crate) struct ScriptedStorage {
    answers: Mutex<VecDeque<StorageAnswer>>,
    recorded: Mutex<Vec<(String, String)>>,
}

impl ScriptedStorage {
    pub(crate) fn new(answer: StorageAnswer) -> Self {
        Self {
            answers: Mutex::new(VecDeque::from([answer])),
            recorded: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn calls(&self) -> Vec<(String, String)> {
        self.recorded.lock().unwrap().clone()
    }
}

#[async_trait]
impl InputFileStorage for ScriptedStorage {
    type Error = io::Error;

    async fn download(
        &self,
        storage_backend: &str,
        storage_url: &str,
    ) -> Result<Vec<u8>, DownloadError<io::Error>> {
        self.recorded
            .lock()
            .unwrap()
            .push((storage_backend.to_owned(), storage_url.to_owned()));
        let answer = self.answers.lock().unwrap().pop_front();
        match answer {
            Some(StorageAnswer::Content(content)) => Ok(content),
            Some(StorageAnswer::Refused(message)) => Err(DownloadError::Refused { message }),
            Some(StorageAnswer::Failed(message)) => {
                Err(DownloadError::Storage(io::Error::other(message)))
            }
            None => Ok(Vec::new()),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Uploaded {
    pub filename: String,
    pub content: String,
    pub content_type: String,
    pub target_storage: String,
    pub target_model_names: Vec<String>,
    pub purpose: FilesPurpose,
    pub user_id: Option<String>,
}

pub(crate) struct ScriptedUploader {
    answers: Mutex<VecDeque<Result<String, String>>>,
    uploads: Mutex<Vec<Uploaded>>,
}

impl ScriptedUploader {
    pub(crate) fn new(answers: Vec<Result<String, String>>) -> Self {
        Self {
            answers: Mutex::new(VecDeque::from(answers)),
            uploads: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn uploads(&self) -> Vec<Uploaded> {
        self.uploads.lock().unwrap().clone()
    }
}

#[async_trait]
impl ResultFileUploader for ScriptedUploader {
    type Error = io::Error;

    async fn upload(&self, upload: ResultUpload<'_>) -> Result<String, io::Error> {
        self.uploads.lock().unwrap().push(Uploaded {
            filename: upload.filename.to_owned(),
            content: String::from_utf8(upload.content.to_vec()).unwrap(),
            content_type: upload.content_type.to_owned(),
            target_storage: upload.target_storage.to_owned(),
            target_model_names: upload.target_model_names.to_vec(),
            purpose: upload.purpose,
            user_id: upload.principal.user_id.clone(),
        });
        let answer = self.answers.lock().unwrap().pop_front();
        match answer {
            Some(Ok(file_id)) => Ok(file_id),
            Some(Err(message)) => Err(io::Error::other(message)),
            None => Ok("file-generated".to_owned()),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum RouterAnswer {
    Body(String),
    Failure(RowFailure),
    AfterBody { seconds: u64, body: String },
    Hang,
}

#[derive(Clone, Debug)]
pub(crate) struct RouterCall {
    pub method: RouterMethod,
    pub params: JsonObject,
}

pub(crate) struct ScriptedRouter {
    pub(crate) model_ids: Vec<String>,
    pub(crate) supported: Vec<RouterMethod>,
    pub(crate) reject: Option<String>,
    pub(crate) answers: Mutex<VecDeque<RouterAnswer>>,
    pub(crate) calls: Mutex<Vec<RouterCall>>,
    pub(crate) active: AtomicUsize,
    pub(crate) max_active: AtomicUsize,
}

impl ScriptedRouter {
    pub(crate) fn new(
        model_ids: Vec<String>,
        supported: Vec<RouterMethod>,
        answers: Vec<RouterAnswer>,
    ) -> Self {
        Self {
            model_ids,
            supported,
            reject: None,
            answers: Mutex::new(VecDeque::from(answers)),
            calls: Mutex::new(Vec::new()),
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
        }
    }

    pub(crate) fn calls(&self) -> Vec<RouterCall> {
        self.calls.lock().unwrap().clone()
    }

    pub(crate) fn max_active(&self) -> usize {
        self.max_active.load(Ordering::SeqCst)
    }

    pub(crate) fn set_answers(&self, answers: Vec<RouterAnswer>) {
        *self.answers.lock().unwrap() = VecDeque::from(answers);
    }
}

pub(crate) fn body_answer(label: &str) -> RouterAnswer {
    RouterAnswer::Body(serde_json::to_string(&answer_body(label)).unwrap())
}

#[async_trait]
impl BatchRouter for ScriptedRouter {
    fn model_ids(&self, _model_name: &str) -> Vec<String> {
        self.model_ids.clone()
    }

    fn reject_body(&self, _body: &JsonObject, _model: &str) -> Option<String> {
        self.reject.clone()
    }

    fn supports(&self, method: RouterMethod) -> bool {
        self.supported.contains(&method)
    }

    async fn dispatch(
        &self,
        method: RouterMethod,
        params: &JsonObject,
    ) -> Result<Json, RowFailure> {
        self.calls.lock().unwrap().push(RouterCall {
            method,
            params: params.clone(),
        });
        let answer = self.answers.lock().unwrap().pop_front();
        match answer {
            Some(RouterAnswer::Body(text)) => Ok(serde_json::from_str(&text).unwrap()),
            Some(RouterAnswer::Failure(failure)) => Err(failure),
            Some(RouterAnswer::AfterBody { seconds, body }) => {
                let active = self.active.fetch_add(1, Ordering::SeqCst).saturating_add(1);
                self.max_active.fetch_max(active, Ordering::SeqCst);
                sleep(Duration::from_secs(seconds)).await;
                self.active.fetch_sub(1, Ordering::SeqCst);
                Ok(Json::Object(serde_json::from_str(&body).unwrap()))
            }
            Some(RouterAnswer::Hang) => {
                pending::<()>().await;
                Ok(Json::Object(JsonObject::new()))
            }
            None => Ok(Json::Object(JsonObject::new())),
        }
    }
}

#[derive(Debug)]
struct Cursor {
    values: Vec<f64>,
    position: usize,
}

impl Cursor {
    fn new(values: Vec<f64>) -> Self {
        Self {
            values,
            position: 0,
        }
    }

    fn next(&mut self) -> f64 {
        let value = self
            .values
            .get(self.position)
            .copied()
            .or_else(|| self.values.last().copied())
            .unwrap_or(0.0_f64);
        self.position = self.position.saturating_add(1);
        value
    }
}

pub(crate) struct ScriptedClock {
    wall: Mutex<Cursor>,
    monotonic: Mutex<Cursor>,
    utc: DateTime<Utc>,
}

impl ScriptedClock {
    pub(crate) fn new(wall: Vec<f64>, monotonic: Vec<f64>) -> Self {
        Self {
            wall: Mutex::new(Cursor::new(wall)),
            monotonic: Mutex::new(Cursor::new(monotonic)),
            utc: DateTime::from_timestamp(1_000_000, 0).unwrap(),
        }
    }
}

impl RunnerClock for ScriptedClock {
    fn wall_time(&self) -> WallTime {
        let seconds = self.wall.lock().unwrap().next();
        WallTime {
            seconds,
            whole_seconds: seconds.trunc().to_i64().unwrap_or(0),
        }
    }

    fn utc_now(&self) -> DateTime<Utc> {
        self.utc
    }

    fn monotonic_seconds(&self) -> f64 {
        self.monotonic.lock().unwrap().next()
    }
}

pub(crate) struct ScriptedIds {
    hexes: Mutex<VecDeque<String>>,
}

impl ScriptedIds {
    pub(crate) fn new(hexes: Vec<String>) -> Self {
        Self {
            hexes: Mutex::new(VecDeque::from(hexes)),
        }
    }
}

impl IdSource for ScriptedIds {
    fn next_hex(&self) -> String {
        self.hexes
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| "generated".to_owned())
    }
}

pub(crate) type RecordedCall = (String, String, String, String, String);

#[derive(Debug, Default)]
pub(crate) struct RecordedMetrics {
    calls: Mutex<Vec<RecordedCall>>,
}

impl RecordedMetrics {
    pub(crate) fn calls(&self) -> Vec<RecordedCall> {
        self.calls.lock().unwrap().clone()
    }
}

impl BatchMetrics for RecordedMetrics {
    fn record_batch_created(&self, created: BatchCreated<'_>) {
        self.calls.lock().unwrap().push((
            created.model.to_owned(),
            created.provider.to_owned(),
            created.user.to_owned(),
            created.user_email.to_owned(),
            created.key_alias.to_owned(),
        ));
    }
}

pub(crate) struct Harness {
    pub store: MemoryStore,
    pub files: ScriptedFiles,
    pub storage: ScriptedStorage,
    pub uploader: ScriptedUploader,
    pub router: ScriptedRouter,
    pub clock: ScriptedClock,
    pub metrics: RecordedMetrics,
    pub ids: ScriptedIds,
    pub settings: ExecutedBatchRunnerSettings,
    pub limits: ApiLimits,
}

pub(crate) type TestRunnerError =
    RunnerError<MemoryStore, ScriptedFiles, ScriptedStorage, ScriptedUploader>;

impl Harness {
    pub(crate) fn new() -> Self {
        let table = Arc::new(Mutex::new(TableState::default()));
        Self {
            store: MemoryStore::new(Arc::clone(&table)),
            files: ScriptedFiles {
                table,
                unified_batch_id: "litellm_batch_unified".to_owned(),
                file: Mutex::new(Some(managed_file(
                    Some("litellm_db"),
                    Some("s3://bucket/input.jsonl"),
                ))),
                unified_requests: Mutex::new(Vec::new()),
            },
            storage: ScriptedStorage::new(StorageAnswer::Content(input_lines(&["req-1", "req-2"]))),
            uploader: ScriptedUploader::new(vec![
                Ok("file-output".to_owned()),
                Ok("file-error".to_owned()),
            ]),
            router: ScriptedRouter::new(
                vec!["deployment-1".to_owned()],
                vec![RouterMethod::Completion],
                vec![
                    RouterAnswer::Body(serde_json::to_string(&answer_body("chatcmpl-1")).unwrap()),
                    RouterAnswer::Body(serde_json::to_string(&answer_body("chatcmpl-2")).unwrap()),
                ],
            ),
            clock: ScriptedClock::new(vec![1000.0_f64], vec![0.0_f64]),
            metrics: RecordedMetrics::default(),
            ids: ScriptedIds::new(vec!["abc123".to_owned()]),
            settings: settings(1, 86_400),
            limits: ApiLimits::default(),
        }
    }

    pub(crate) fn runner(
        &self,
    ) -> ExecutedBatchRunner<'_, MemoryStore, ScriptedFiles, ScriptedStorage, ScriptedUploader>
    {
        ExecutedBatchRunner::new(
            RunnerDependencies {
                store: &self.store,
                files: &self.files,
                storage: &self.storage,
                uploader: &self.uploader,
                router: &self.router,
                clock: &self.clock,
                metrics: &self.metrics,
                ids: &self.ids,
            },
            self.limits,
            self.settings,
        )
    }

    pub(crate) async fn execute(
        &self,
        input: &ExecutedBatchRunnerInput,
    ) -> Result<
        ExecutedBatchRunnerResult,
        RunnerError<MemoryStore, ScriptedFiles, ScriptedStorage, ScriptedUploader>,
    > {
        let runner = self.runner();
        let result = runner.execute(input).await;
        if let Ok(ExecutedBatchRunnerResult::Created(created)) = &result {
            runner.run(&created.run).await;
        }
        result
    }
}

#[derive(Deserialize)]
pub(crate) struct UploadedLine {
    pub id: String,
    pub custom_id: String,
    pub response: Option<UploadedResponse>,
    pub error: Option<UploadedError>,
}

#[derive(Deserialize)]
pub(crate) struct UploadedResponse {
    pub status_code: i64,
    pub request_id: String,
    pub body: JsonObject,
}

#[derive(Deserialize)]
pub(crate) struct UploadedError {
    pub code: String,
    pub message: String,
}

pub(crate) fn uploaded_lines(upload: &Uploaded) -> Vec<UploadedLine> {
    upload
        .content
        .lines()
        .map(|line| serde_json::from_str::<UploadedLine>(line).unwrap())
        .collect()
}

pub(crate) fn assert_created_batch(created: &CreatedBatch) {
    assert_eq!(created.batch.id, "litellm_batch_unified");
    assert_eq!(created.batch.status, BatchStatus::Validating);
    assert_eq!(created.batch.endpoint, "/v1/chat/completions");
    assert_eq!(created.batch.completion_window, "24h");
    assert_eq!(created.batch.input_file_id, "file-input");
    assert_eq!(created.batch.created_at, 1000);
    assert_eq!(created.batch.expires_at, Some(87_400));
    assert_eq!(created.batch.model.as_deref(), Some("gpt-4o"));
    assert_eq!(
        created.batch.metadata,
        Some(IndexMap::from([("trace".to_owned(), "t1".to_owned())]))
    );
    let counts = created.batch.request_counts.as_ref().unwrap();
    assert_eq!((counts.completed, counts.failed, counts.total), (0, 0, 2));
    assert_eq!(created.run.llm_batch_id, "litellm_batch_abc123");
    assert_eq!(created.run.deadline.to_bits(), 87_400.0_f64.to_bits());
}

pub(crate) fn assert_stored_batch_row(harness: &Harness) {
    let stored = harness.files.stored();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].unified_object_id, "litellm_batch_unified");
    assert_eq!(stored[0].model_object_id, "litellm_batch_abc123");
    assert_eq!(stored[0].purpose, ManagedObjectPurpose::Batch);
    assert_eq!(stored[0].request_tags, Some(vec!["tag-a".to_owned()]));
    assert_eq!(stored[0].batch.status, BatchStatus::Validating);
    assert_eq!(stored[0].user_id, None);
    assert!(stored[0].persist_attribution);
    assert!(stored[0].batch_processed);
    assert_eq!(harness.files.file_queries(), vec!["file-input".to_owned()]);
    let requests = harness.files.unified_batch_requests();
    assert_eq!(requests[0].1, "deployment-1");
    assert_eq!(harness.store.cas_calls()[0].updated_by, None);
    assert_eq!(
        harness.storage.calls(),
        vec![(
            "litellm_db".to_owned(),
            "s3://bucket/input.jsonl".to_owned()
        )]
    );
}

pub(crate) fn assert_completed_batch(harness: &Harness) {
    let final_batch = harness.store.batch().unwrap();
    assert_eq!(final_batch.status, BatchStatus::Completed);
    assert_eq!(final_batch.in_progress_at, Some(1000));
    assert_eq!(final_batch.finalizing_at, Some(1000));
    assert_eq!(final_batch.completed_at, Some(1000));
    assert_eq!(final_batch.cancelled_at, None);
    let counts = final_batch.request_counts.as_ref().unwrap();
    assert_eq!((counts.completed, counts.failed, counts.total), (2, 0, 2));
    assert_eq!(final_batch.output_file_id.as_deref(), Some("file-output"));
    assert_eq!(final_batch.error_file_id, None);
    assert_eq!(harness.store.status_loads(), 1);
}

fn assert_output_lines(upload: &Uploaded) {
    let lines = uploaded_lines(upload);
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0].custom_id, "req-1");
    assert_eq!(lines[1].custom_id, "req-2");
    let first = lines[0].response.as_ref().unwrap();
    assert_eq!(first.status_code, 200);
    assert!(first.request_id.starts_with("req_"));
    assert!(lines[0].id.starts_with("batch_req_"));
    assert!(lines[0].error.is_none());
}

pub(crate) fn assert_published_output(harness: &Harness) {
    let uploads = harness.uploader.uploads();
    assert_eq!(uploads.len(), 1);
    assert_eq!(uploads[0].filename, "litellm_batch_abc123_output.jsonl");
    assert_eq!(uploads[0].content_type, "application/jsonl");
    assert_eq!(uploads[0].target_storage, "litellm_db");
    assert_eq!(uploads[0].target_model_names, vec!["gpt-4o".to_owned()]);
    assert_eq!(uploads[0].purpose, FilesPurpose::BatchOutput);
    assert_eq!(uploads[0].user_id, None);
    assert!(uploads[0].content.ends_with('\n'));
    assert_output_lines(&uploads[0]);
}

pub(crate) fn assert_row_dispatch(harness: &Harness) {
    let calls = harness.router.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].method, RouterMethod::Completion);
    assert_eq!(
        calls[0].params.get("model"),
        Some(&Json::Text("gpt-4o".to_owned()))
    );
    assert_eq!(
        calls[0].params.get("disable_fallbacks"),
        Some(&Json::Bool(true))
    );
    let Json::Object(metadata) = calls[0].params.get("metadata").unwrap() else {
        panic!("the row metadata is an object");
    };
    assert_eq!(
        metadata.get("batch_id"),
        Some(&Json::Text("litellm_batch_unified".to_owned()))
    );
    assert_eq!(
        metadata.get("tags"),
        Some(&Json::List(vec![Json::Text("tag-a".to_owned())]))
    );
    assert_eq!(metadata.get("user_api_key"), Some(&Json::Null));
}

pub(crate) fn assert_creation_metric(harness: &Harness) {
    let metrics = harness.metrics.calls();
    assert_eq!(metrics.len(), 1);
    assert_eq!(
        metrics[0],
        (
            "gpt-4o".to_owned(),
            "openai".to_owned(),
            String::new(),
            String::new(),
            String::new()
        )
    );
}

pub(crate) fn assert_partial_uploads(harness: &Harness) {
    let uploads = harness.uploader.uploads();
    assert_eq!(uploads.len(), 2);
    assert_eq!(uploads[0].filename, "litellm_batch_abc123_output.jsonl");
    assert_eq!(uploads[1].filename, "litellm_batch_abc123_error.jsonl");
    let succeeded = uploaded_lines(&uploads[0]);
    assert_eq!(succeeded.len(), 1);
    assert_eq!(succeeded[0].custom_id, "req-1");
    let failed = uploaded_lines(&uploads[1]);
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].custom_id, "req-2");
    let response = failed[0].response.as_ref().unwrap();
    assert_eq!(response.status_code, 429);
    let Json::Object(error) = response.body.get("error").unwrap() else {
        panic!("the failed row keeps an error body");
    };
    assert_eq!(
        error.get("type"),
        Some(&Json::Text("RateLimitError".to_owned()))
    );
    assert_eq!(
        error.get("message"),
        Some(&Json::Text("slow down".to_owned()))
    );
    assert_eq!(error.get("param"), Some(&Json::Null));
    assert_eq!(error.get("code"), Some(&Json::Null));
    assert!(failed[0].error.is_none());
}

pub(crate) fn assert_result_file_uploads(harness: &Harness) {
    let uploads = harness.uploader.uploads();
    assert_eq!(uploads.len(), 2);
    assert_eq!(uploads[0].filename, "litellm_batch_abc123_output.jsonl");
    assert_eq!(uploads[1].filename, "litellm_batch_abc123_error.jsonl");
    assert_eq!(uploads[1].target_storage, "litellm_db");
    assert_eq!(uploads[1].target_model_names, vec!["gpt-4o".to_owned()]);
    let succeeded = uploaded_lines(&uploads[0]);
    assert_eq!(succeeded.len(), 1);
    assert_eq!(succeeded[0].custom_id, "req-1");
    let failed = uploaded_lines(&uploads[1]);
    assert_eq!(failed.len(), 2);
    assert_eq!(failed[0].custom_id, "req-2");
    assert_eq!(failed[0].response.as_ref().unwrap().status_code, 400);
    assert_eq!(failed[1].custom_id, "req-3");
    assert_eq!(failed[1].error.as_ref().unwrap().code, "batch_expired");
}
