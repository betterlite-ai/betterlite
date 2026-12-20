use betterlite_db::managed_resource_rows::files::ManagedObjectPurpose;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::batches::records::{
    BatchObject, BatchObjectKind, BatchStatus as StoredStatus, RequestCounts,
};
use serde_json::Map;

use crate::api::executed_batch_input::BatchInputLine;
use crate::api::executed_batch_input::parse::{
    BatchEndpoint, BodyRejection, ParsedBatchInput, parse_batch_input, validate_endpoint,
};
use crate::api::executed_batch_input::row::batch_error;
use crate::api::file_routing_ids::EXECUTED_BATCH_ID_PREFIX;

use super::error::RunnerError;
use super::ports::{
    BatchCreated, BatchRouter, BatchStore, DownloadError, InputFileStorage, ManagedBatchFiles,
    ManagedBatchObject, ResultFileUploader, WallTime,
};
use super::records::endpoint_name;
use super::{BatchRun, CreateExecutedBatch, CreatedBatch, UPLOAD_GUIDANCE};

const COMPLETION_WINDOW: &str = "24h";

impl<Store, Files, Storage, Uploader>
    super::runner::ExecutedBatchRunner<'_, Store, Files, Storage, Uploader>
where
    Store: BatchStore,
    Files: ManagedBatchFiles,
    Storage: InputFileStorage,
    Uploader: ResultFileUploader,
{
    pub(super) async fn create(
        &self,
        input: &CreateExecutedBatch,
    ) -> Result<CreatedBatch, RunnerError<Store, Files, Storage, Uploader>> {
        let endpoint = validate_endpoint(input.request.endpoint.map(endpoint_name))?;
        let content = self.download_input(&input.input_file_id).await?;
        let rejection = ModelRejection {
            router: self.deps.router,
            model: &input.model,
        };
        let lines = match parse_batch_input(&content, endpoint, &rejection, &self.limits)? {
            ParsedBatchInput::Lines(lines) => lines,
            ParsedBatchInput::Invalid(invalid) => {
                let message = format!("Invalid batch input file: {}", invalid.describe());
                return Err(RunnerError::<Store, Files, Storage, Uploader>::Proxy(
                    Box::new(batch_error(400, &message)),
                ));
            }
        };
        self.create_batch(input, endpoint, lines).await
    }

    async fn create_batch(
        &self,
        input: &CreateExecutedBatch,
        endpoint: BatchEndpoint,
        lines: Vec<BatchInputLine>,
    ) -> Result<CreatedBatch, RunnerError<Store, Files, Storage, Uploader>> {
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
        let batch_spec = NewBatch {
            input,
            endpoint,
            unified_batch_id: &unified_batch_id,
            now,
            total,
            completion_window_seconds: self.settings.completion_window_seconds,
        };
        let batch = new_batch(&batch_spec);
        self.persist_created_batch(input, &unified_batch_id, &llm_batch_id, &batch)
            .await?;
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

    async fn persist_created_batch(
        &self,
        input: &CreateExecutedBatch,
        unified_batch_id: &str,
        llm_batch_id: &str,
        batch: &BatchObject,
    ) -> Result<(), RunnerError<Store, Files, Storage, Uploader>> {
        self.deps
            .files
            .store_unified_object_id(ManagedBatchObject {
                unified_object_id: unified_batch_id,
                batch,
                model_object_id: llm_batch_id,
                file_purpose: ManagedObjectPurpose::Batch,
                principal: &input.principal,
                request_tags: input.request_tags.as_deref(),
                persist_attribution: true,
                batch_processed: true,
            })
            .await
            .map_err(RunnerError::<Store, Files, Storage, Uploader>::Files)?;
        self.deps.metrics.record_batch_created(BatchCreated {
            model: &input.model,
            provider: &input.provider,
            user: input.principal.user_id.as_deref().unwrap_or_default(),
            user_email: input.principal.user_email.as_deref().unwrap_or_default(),
            key_alias: input.principal.key_alias.as_deref().unwrap_or_default(),
        });
        Ok(())
    }

    async fn download_input(
        &self,
        unified_input_file_id: &str,
    ) -> Result<Vec<u8>, RunnerError<Store, Files, Storage, Uploader>> {
        let mapped_file = self
            .deps
            .files
            .get_unified_file_id(unified_input_file_id)
            .await
            .map_err(RunnerError::<Store, Files, Storage, Uploader>::Files)?;
        let missing = format!(
            "LiteLLM does not hold the content of input file {unified_input_file_id}: {UPLOAD_GUIDANCE}"
        );
        let Some(stored) = mapped_file else {
            return Err(RunnerError::<Store, Files, Storage, Uploader>::Proxy(
                Box::new(batch_error(400, &missing)),
            ));
        };
        let Some(backend) = stored.storage_backend else {
            return Err(RunnerError::<Store, Files, Storage, Uploader>::Proxy(
                Box::new(batch_error(400, &missing)),
            ));
        };
        let Some(url) = stored.storage_url else {
            return Err(RunnerError::<Store, Files, Storage, Uploader>::Proxy(
                Box::new(batch_error(400, &missing)),
            ));
        };
        match self.deps.storage.download(&backend, &url).await {
            Ok(content) => Ok(content),
            Err(DownloadError::Refused { message }) => {
                Err(RunnerError::<Store, Files, Storage, Uploader>::Proxy(
                    Box::new(batch_error(400, &message)),
                ))
            }
            Err(DownloadError::Storage(source)) => {
                Err(RunnerError::<Store, Files, Storage, Uploader>::Download(
                    source,
                ))
            }
        }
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
fn new_batch(spec: &NewBatch<'_>) -> BatchObject {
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
