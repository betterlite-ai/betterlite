use betterlite_db::auxiliary_repository::batch::BatchUnchanged;
use betterlite_db::managed_resource_rows::files::ManagedObjectPurpose;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::batches::records::{
    BatchObject, BatchObjectKind, BatchStatus as StoredStatus, RequestCounts,
};
use chrono::TimeDelta;
use serde_json::Map;

use crate::api::api_boundaries::ApiLimits;
use crate::api::executed_batch_input::parse::{
    BatchEndpoint, BodyRejection, ParsedBatchInput, parse_batch_input, validate_endpoint,
};
use crate::api::executed_batch_input::transition::{STALE_AFTER_SECONDS, TERMINAL_STATUSES};
use crate::api::file_routing_ids::EXECUTED_BATCH_ID_PREFIX;
use crate::api::request_principal_metadata::PrincipalFacts;

use super::error::RunnerError;
use super::ports::{
    BatchCreated, BatchMetrics, BatchRouter, BatchStore, DownloadError, IdSource, InputFileStorage,
    ManagedBatchFiles, ManagedBatchObject, ResultFileUploader, RunnerClock, WallTime,
};
use super::records::{endpoint_name, failure_errors, status_name};
use super::{
    BatchRun, CancelExecutedBatch, CreateExecutedBatch, CreatedBatch, ExecutedBatchRunnerInput,
    ExecutedBatchRunnerResult, ExecutedBatchRunnerSettings, FailAbandonedExecutedBatch,
    RUNNER_LOST_MESSAGE, UPLOAD_GUIDANCE,
};

const COMPLETION_WINDOW: &str = "24h";

// the transports, clock and metrics one runner is built with
pub struct RunnerDependencies<'deps, Store, Files, Storage, Uploader> {
    pub store: &'deps Store,
    pub files: &'deps Files,
    pub storage: &'deps Storage,
    pub uploader: &'deps Uploader,
    pub router: &'deps dyn BatchRouter,
    pub clock: &'deps dyn RunnerClock,
    pub metrics: &'deps dyn BatchMetrics,
    pub ids: &'deps dyn IdSource,
}

pub struct ExecutedBatchRunner<'deps, Store, Files, Storage, Uploader> {
    pub(super) deps: RunnerDependencies<'deps, Store, Files, Storage, Uploader>,
    pub(super) limits: ApiLimits,
    pub(super) settings: ExecutedBatchRunnerSettings,
}

impl<'deps, Store, Files, Storage, Uploader>
    ExecutedBatchRunner<'deps, Store, Files, Storage, Uploader>
where
    Store: BatchStore,
    Files: ManagedBatchFiles,
    Storage: InputFileStorage,
    Uploader: ResultFileUploader,
{
    #[must_use]
    pub fn new(
        deps: RunnerDependencies<'deps, Store, Files, Storage, Uploader>,
        limits: ApiLimits,
        settings: ExecutedBatchRunnerSettings,
    ) -> Self {
        Self {
            deps,
            limits,
            settings,
        }
    }

    // create starts the run and hands it to the caller, which owns the task that awaits it
    pub async fn execute(
        &self,
        input: &ExecutedBatchRunnerInput,
    ) -> Result<ExecutedBatchRunnerResult, RunnerError<Store, Files, Storage, Uploader>> {
        match input {
            ExecutedBatchRunnerInput::Create(create) => {
                let created = self.create(create).await?;
                self.run(&created.run).await;
                Ok(ExecutedBatchRunnerResult::Created(created))
            }
            ExecutedBatchRunnerInput::Cancel(cancel) => Ok(ExecutedBatchRunnerResult::Cancelled(
                self.cancel(cancel).await?,
            )),
            ExecutedBatchRunnerInput::FailAbandoned(abandoned) => Ok(
                ExecutedBatchRunnerResult::Failed(self.fail_abandoned(abandoned).await?),
            ),
        }
    }

    async fn create(
        &self,
        input: &CreateExecutedBatch,
    ) -> Result<CreatedBatch, RunnerError<Store, Files, Storage, Uploader>> {
        let endpoint = validate_endpoint(input.request.endpoint.and_then(endpoint_name))?;
        let content = self.download_input(&input.input_file_id).await?;
        let rejection = ModelRejection {
            router: self.deps.router,
            model: &input.model,
        };
        let lines = match parse_batch_input(&content, endpoint, &rejection, &self.limits)? {
            ParsedBatchInput::Lines(lines) => lines,
            ParsedBatchInput::Invalid(invalid) => {
                let message = format!("Invalid batch input file: {}", invalid.describe());
                return Err(RunnerError::rejected(400, &message));
            }
        };
        let llm_batch_id = format!("{EXECUTED_BATCH_ID_PREFIX}{}", self.deps.ids.next_hex());
        let model_id = self
            .deps
            .router
            .model_ids(&input.model)
            .into_iter()
            .next()
            .unwrap_or_else(|| input.model.clone());
        let unified_batch_id = self
            .deps
            .files
            .get_unified_batch_id(&llm_batch_id, &model_id);
        let now = self.deps.clock.wall_time();
        let total = i64::try_from(lines.len()).unwrap_or(i64::MAX);
        let batch = new_batch(NewBatch {
            input,
            endpoint,
            unified_batch_id: &unified_batch_id,
            now,
            total,
            completion_window_seconds: self.settings.completion_window_seconds,
        });
        self.deps
            .files
            .store_unified_object_id(ManagedBatchObject {
                unified_object_id: &unified_batch_id,
                batch: &batch,
                model_object_id: &llm_batch_id,
                file_purpose: ManagedObjectPurpose::Batch,
                principal: &input.principal,
                request_tags: input.request_tags.as_deref(),
                persist_attribution: true,
                batch_processed: true,
            })
            .await
            .map_err(RunnerError::Files)?;
        self.deps.metrics.record_batch_created(BatchCreated {
            model: &input.model,
            provider: &input.provider,
            user: input.principal.user_id.as_deref().unwrap_or_default(),
            user_email: input.principal.user_email.as_deref().unwrap_or_default(),
            key_alias: input.principal.key_alias.as_deref().unwrap_or_default(),
        });
        let run = BatchRun {
            unified_batch_id,
            llm_batch_id,
            model: input.model.clone(),
            endpoint,
            lines,
            principal: input.principal.clone(),
            request_tags: input.request_tags.clone().unwrap_or_default(),
            deadline: now
                .seconds
                .mul_add(1.0, f64::from(self.settings.completion_window_seconds)),
        };
        Ok(CreatedBatch { batch, run })
    }

    async fn download_input(
        &self,
        unified_input_file_id: &str,
    ) -> Result<Vec<u8>, RunnerError<Store, Files, Storage, Uploader>> {
        let stored = self
            .deps
            .files
            .get_unified_file_id(unified_input_file_id)
            .await
            .map_err(RunnerError::Files)?;
        let missing = format!(
            "LiteLLM does not hold the content of input file {unified_input_file_id}: {UPLOAD_GUIDANCE}"
        );
        let Some(stored) = stored else {
            return Err(RunnerError::rejected(400, &missing));
        };
        let Some(backend) = stored.storage_backend else {
            return Err(RunnerError::rejected(400, &missing));
        };
        let Some(url) = stored.storage_url else {
            return Err(RunnerError::rejected(400, &missing));
        };
        match self.deps.storage.download(&backend, &url).await {
            Ok(content) => Ok(content),
            Err(DownloadError::Refused { message }) => Err(RunnerError::rejected(400, &message)),
            Err(DownloadError::Storage(source)) => Err(RunnerError::Download(source)),
        }
    }

    async fn cancel(
        &self,
        input: &CancelExecutedBatch,
    ) -> Result<BatchObject, RunnerError<Store, Files, Storage, Uploader>> {
        let batch_id = input.batch_id.as_str();
        loop {
            let Some(current) = self
                .deps
                .store
                .load_batch(batch_id)
                .await
                .map_err(RunnerError::Store)?
            else {
                return Err(RunnerError::rejected(
                    404,
                    &format!("Batch {batch_id} not found"),
                ));
            };
            let current_status = status_name(current.status);
            if TERMINAL_STATUSES.contains(&current_status) {
                return Err(RunnerError::rejected(
                    400,
                    &format!("Cannot cancel a batch with status '{current_status}'"),
                ));
            }
            if current.status == StoredStatus::Cancelling {
                return Ok(current);
            }
            let mut cancelling = current.clone();
            cancelling.status = StoredStatus::Cancelling;
            cancelling.cancelling_at = Some(self.deps.clock.wall_time().whole_seconds);
            let unchanged = BatchUnchanged {
                unified_object_id: None,
                status: Some(current_status.to_owned()),
                updated_before: None,
            };
            let updated_by = input.principal.user_id.as_deref();
            if self
                .deps
                .store
                .compare_and_set(&cancelling, &unchanged, updated_by)
                .await
                .map_err(RunnerError::Store)?
            {
                return Ok(cancelling);
            }
        }
    }

    async fn fail_abandoned(
        &self,
        input: &FailAbandonedExecutedBatch,
    ) -> Result<BatchObject, RunnerError<Store, Files, Storage, Uploader>> {
        let batch = &input.batch;
        let mut failed = batch.clone();
        failed.status = StoredStatus::Failed;
        failed.failed_at = Some(self.deps.clock.wall_time().whole_seconds);
        failed.errors = Some(failure_errors("runner_lost", RUNNER_LOST_MESSAGE));
        let now = self.deps.clock.utc_now();
        let untouched = now
            .checked_sub_signed(TimeDelta::seconds(STALE_AFTER_SECONDS))
            .unwrap_or(now);
        let unchanged = BatchUnchanged {
            unified_object_id: None,
            status: Some(status_name(batch.status).to_owned()),
            updated_before: Some(untouched),
        };
        let updated_by = input.principal.user_id.as_deref();
        if self
            .deps
            .store
            .compare_and_set(&failed, &unchanged, updated_by)
            .await
            .map_err(RunnerError::Store)?
        {
            return Ok(failed);
        }
        Ok(self
            .deps
            .store
            .load_batch(&batch.id)
            .await
            .map_err(RunnerError::Store)?
            .unwrap_or_else(|| batch.clone()))
    }
}

// _body_rejection: the safety scan runs against the model the batch executes, and a rejection refuses the file
struct ModelRejection<'scan> {
    router: &'scan dyn BatchRouter,
    model: &'scan str,
}

impl BodyRejection for ModelRejection<'_> {
    fn reject(&self, body: &JsonObject) -> Option<String> {
        self.router.reject_body(body, self.model)
    }
}

struct NewBatch<'scan> {
    input: &'scan CreateExecutedBatch,
    endpoint: BatchEndpoint,
    unified_batch_id: &'scan str,
    now: WallTime,
    total: i64,
    completion_window_seconds: u32,
}

// The validating row create stores before the run starts; its deadline is the wall clock the row timeouts read
fn new_batch(spec: NewBatch<'_>) -> BatchObject {
    BatchObject {
        id: spec.unified_batch_id.to_owned(),
        completion_window: COMPLETION_WINDOW.to_owned(),
        created_at: spec.now.whole_seconds,
        endpoint: spec.endpoint.as_str().to_owned(),
        input_file_id: spec.input.input_file_id.clone(),
        object: BatchObjectKind::Batch,
        status: StoredStatus::Validating,
        cancelled_at: None,
        cancelling_at: None,
        completed_at: None,
        error_file_id: None,
        errors: None,
        expired_at: None,
        expires_at: Some(
            spec.now
                .whole_seconds
                .saturating_add(i64::from(spec.completion_window_seconds)),
        ),
        failed_at: None,
        finalizing_at: None,
        in_progress_at: None,
        metadata: spec.input.request.metadata.clone(),
        model: Some(spec.input.model.clone()),
        output_file_id: None,
        request_counts: Some(RequestCounts {
            completed: 0,
            failed: 0,
            total: spec.total,
        }),
        usage: None,
        provider_fields: Map::new(),
    }
}
