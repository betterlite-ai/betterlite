use std::pin::pin;

use betterlite_db::auxiliary_repository::batch::BatchUnchanged;
use betterlite_openai::batches::records::{
    BatchObject, BatchStatus as StoredStatus, RequestCounts,
};
use futures_util::future::{Either, select};
use tokio::time::sleep;

use crate::api::executed_batch_input::row::ResultRow;
use crate::api::executed_batch_input::transition::{
    BatchStatus as TransitionStatus, TERMINAL_STATUSES, resolve_transition,
};

use super::BatchRun;
use super::error::RunnerError;
use super::ports::{BatchStore, InputFileStorage, ManagedBatchFiles, ResultFileUploader};
use super::records::{
    BatchUpdate, OptionalFileUpdate, apply_update, failure_errors, set_status_at, status_name,
};
use super::rows::ResultKind;
use super::runner::ExecutedBatchRunner;

impl<Store, Files, Storage, Uploader> ExecutedBatchRunner<'_, Store, Files, Storage, Uploader>
where
    Store: BatchStore,
    Files: ManagedBatchFiles,
    Storage: InputFileStorage,
    Uploader: ResultFileUploader,
{
    // _run: a heartbeat touches the row while the rows execute, and any failure marks the batch failed
    pub async fn run(&self, run: &BatchRun) {
        let execution = pin!(self.execute_run(run));
        let heartbeat = pin!(self.heartbeat(run));
        if let Either::Left((result, _heartbeat)) = select(execution, heartbeat).await {
            if let Err(error) = result {
                tracing::error!(
                    "LiteLLM-executed batch {} failed: {}",
                    run.unified_batch_id,
                    error
                );
                let update = BatchUpdate {
                    errors: Some(failure_errors("internal_error", &error.to_string())),
                    output_file_id: OptionalFileUpdate::Keep,
                    error_file_id: OptionalFileUpdate::Keep,
                    request_counts: None,
                };
                if let Err(advance_error) =
                    self.advance(run, TransitionStatus::Failed, &update).await
                {
                    tracing::error!(
                        "LiteLLM-executed batch {} could not be marked failed: {}",
                        run.unified_batch_id,
                        advance_error
                    );
                }
            }
        }
    }

    async fn heartbeat(&self, run: &BatchRun) {
        loop {
            sleep(self.settings.heartbeat).await;
            if let Err(error) = self.touch(run).await {
                tracing::warn!(
                    "LiteLLM-executed batch {} heartbeat failed: {}",
                    run.unified_batch_id,
                    error
                );
            }
        }
    }

    async fn touch(
        &self,
        run: &BatchRun,
    ) -> Result<(), RunnerError<Store, Files, Storage, Uploader>> {
        self.deps
            .store
            .touch(&run.unified_batch_id, run.principal.user_id.as_deref())
            .await
            .map_err(RunnerError::<Store, Files, Storage, Uploader>::Store)
    }

    // _execute: in_progress, the rows, finalizing, the two result files, then the final status
    async fn execute_run(
        &self,
        run: &BatchRun,
    ) -> Result<(), RunnerError<Store, Files, Storage, Uploader>> {
        self.advance(run, TransitionStatus::InProgress, &BatchUpdate::default())
            .await?;
        let completed = self.run_rows(run).await?;
        let outcomes: Vec<ResultRow> = completed.into_iter().flatten().collect();
        if self
            .advance(run, TransitionStatus::Finalizing, &BatchUpdate::default())
            .await?
            .is_none()
        {
            return Ok(());
        }
        self.finalize_run(run, outcomes).await
    }

    async fn finalize_run(
        &self,
        run: &BatchRun,
        outcomes: Vec<ResultRow>,
    ) -> Result<(), RunnerError<Store, Files, Storage, Uploader>> {
        let succeeded: Vec<&ResultRow> = outcomes
            .iter()
            .filter(|row| matches!(row, ResultRow::Outcome(outcome) if outcome.succeeded))
            .collect();
        let failed: Vec<&ResultRow> = outcomes
            .iter()
            .filter(|row| !matches!(row, ResultRow::Outcome(outcome) if outcome.succeeded))
            .collect();
        let output_file_id = self
            .upload_results(run, ResultKind::Output, &succeeded)
            .await?;
        let error_file_id = self.upload_results(run, ResultKind::Error, &failed).await?;
        let counts = RequestCounts {
            completed: i64::try_from(succeeded.len()).unwrap_or(i64::MAX),
            failed: i64::try_from(failed.len()).unwrap_or(i64::MAX),
            total: i64::try_from(run.lines.len()).unwrap_or(i64::MAX),
        };
        let final_status = if outcomes
            .iter()
            .any(|row| matches!(row, ResultRow::Expired(_)))
        {
            TransitionStatus::Expired
        } else {
            TransitionStatus::Completed
        };
        let update = BatchUpdate {
            errors: None,
            output_file_id: OptionalFileUpdate::Set(output_file_id),
            error_file_id: OptionalFileUpdate::Set(error_file_id),
            request_counts: Some(counts),
        };
        self.advance(run, final_status, &update).await?;
        Ok(())
    }

    // _advance: a compare-and-set on the status this load saw, retried against a fresh load
    pub(super) async fn advance(
        &self,
        run: &BatchRun,
        requested: TransitionStatus,
        update: &BatchUpdate,
    ) -> Result<Option<StoredStatus>, RunnerError<Store, Files, Storage, Uploader>> {
        loop {
            let Some(current) = self
                .deps
                .store
                .load_batch(&run.unified_batch_id)
                .await
                .map_err(RunnerError::<Store, Files, Storage, Uploader>::Store)?
            else {
                return Err(
                    RunnerError::<Store, Files, Storage, Uploader>::MissingBatch {
                        batch_id: run.unified_batch_id.clone(),
                    },
                );
            };
            if TERMINAL_STATUSES.contains(&status_name(current.status)) {
                return Ok(None);
            }
            if let Some(status) = self.try_advance(run, current, requested, update).await? {
                return Ok(Some(status));
            }
        }
    }

    async fn try_advance(
        &self,
        run: &BatchRun,
        current: BatchObject,
        requested: TransitionStatus,
        update: &BatchUpdate,
    ) -> Result<Option<StoredStatus>, RunnerError<Store, Files, Storage, Uploader>> {
        let current_status = status_name(current.status);
        let status = resolve_transition(current_status, requested);
        let mut updated = current;
        updated.status = StoredStatus::from(status);
        set_status_at(
            &mut updated,
            status,
            self.deps.clock.wall_time().whole_seconds,
        );
        apply_update(&mut updated, update);
        let unchanged = BatchUnchanged {
            unified_object_id: None,
            status: Some(current_status.to_owned()),
            updated_before: None,
        };
        let updated_by = run.principal.user_id.as_deref();
        if self
            .deps
            .store
            .compare_and_set(&updated, &unchanged, updated_by)
            .await
            .map_err(RunnerError::<Store, Files, Storage, Uploader>::Store)?
        {
            return Ok(Some(updated.status));
        }
        Ok(None)
    }
}
