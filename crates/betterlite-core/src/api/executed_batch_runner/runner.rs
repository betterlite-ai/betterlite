use betterlite_db::auxiliary_repository::batch::BatchUnchanged;
use betterlite_openai::batches::records::{BatchObject, BatchStatus as StoredStatus};
use chrono::TimeDelta;

use super::error::RunnerError;
use super::ports::{
    BatchMetrics, BatchRouter, BatchStore, IdSource, InputFileStorage, ManagedBatchFiles,
    ResultFileUploader, RunnerClock,
};
use super::records::{failure_errors, status_name};
use super::{
    CancelExecutedBatch, ExecutedBatchRunnerInput, ExecutedBatchRunnerResult,
    ExecutedBatchRunnerSettings, FailAbandonedExecutedBatch, RUNNER_LOST_MESSAGE,
};
use crate::api::api_boundaries::ApiLimits;
use crate::api::executed_batch_input::row::batch_error;
use crate::api::executed_batch_input::transition::{STALE_AFTER_SECONDS, TERMINAL_STATUSES};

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
    pub const fn new(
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

    // create returns the run so the caller can own its background task
    pub async fn execute(
        &self,
        input: &ExecutedBatchRunnerInput,
    ) -> Result<ExecutedBatchRunnerResult, RunnerError<Store, Files, Storage, Uploader>> {
        match input {
            ExecutedBatchRunnerInput::Create(create) => {
                let created = self.create(create).await?;
                Ok(ExecutedBatchRunnerResult::Created(Box::new(created)))
            }
            ExecutedBatchRunnerInput::Cancel(cancel) => Ok(ExecutedBatchRunnerResult::Cancelled(
                self.cancel(cancel).await?,
            )),
            ExecutedBatchRunnerInput::FailAbandoned(abandoned) => Ok(
                ExecutedBatchRunnerResult::Failed(self.fail_abandoned(abandoned).await?),
            ),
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
                .map_err(RunnerError::<Store, Files, Storage, Uploader>::Store)?
            else {
                let message = format!("Batch {batch_id} not found");
                return Err(RunnerError::<Store, Files, Storage, Uploader>::Proxy(
                    Box::new(batch_error(404, &message)),
                ));
            };
            if let Some(cancelled) = self.try_cancel(input, current).await? {
                return Ok(cancelled);
            }
        }
    }

    async fn try_cancel(
        &self,
        input: &CancelExecutedBatch,
        current: BatchObject,
    ) -> Result<Option<BatchObject>, RunnerError<Store, Files, Storage, Uploader>> {
        let current_status = status_name(current.status);
        if TERMINAL_STATUSES.contains(&current_status) {
            let message = format!("Cannot cancel a batch with status '{current_status}'");
            return Err(RunnerError::<Store, Files, Storage, Uploader>::Proxy(
                Box::new(batch_error(400, &message)),
            ));
        }
        if current.status == StoredStatus::Cancelling {
            return Ok(Some(current));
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
            .map_err(RunnerError::<Store, Files, Storage, Uploader>::Store)?
        {
            return Ok(Some(cancelling));
        }
        Ok(None)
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
            .map_err(RunnerError::<Store, Files, Storage, Uploader>::Store)?
        {
            return Ok(failed);
        }
        Ok(self
            .deps
            .store
            .load_batch(&batch.id)
            .await
            .map_err(RunnerError::<Store, Files, Storage, Uploader>::Store)?
            .unwrap_or_else(|| batch.clone()))
    }
}
