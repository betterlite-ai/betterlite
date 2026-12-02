use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_db::auxiliary_repository::batch::BatchUnchanged;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::batches::records::{BatchStatus as StoredStatus, RequestCounts};
use futures_util::stream::{FuturesUnordered, StreamExt as _};

use crate::api::executed_batch_input::BatchInputLine;
use crate::api::executed_batch_input::row::{
    ExpiredRow, ResultRow, RowFailure, RowOutcome, response_body, row_error,
};
use crate::api::executed_batch_input::transition::{
    BatchStatus as TransitionStatus, BatchStatusLoader, StopWatch, TERMINAL_STATUSES,
    resolve_transition,
};

use super::error::RunnerError;
use super::ports::{
    BatchRouter, BatchStore, InputFileStorage, ManagedBatchFiles, ResultFileUploader, RouterMethod,
};
use super::records::{BatchUpdate, apply_update, failure_errors, set_status_at, status_name};
use super::rows::{ResultKind, row_metadata};
use super::runner::ExecutedBatchRunner;
use super::{BatchRun, CANCEL_POLL_SECONDS};

impl<'deps, Store, Files, Storage, Uploader>
    ExecutedBatchRunner<'deps, Store, Files, Storage, Uploader>
where
    Store: BatchStore,
    Files: ManagedBatchFiles,
    Storage: InputFileStorage,
    Uploader: ResultFileUploader,
{
    // _run: a heartbeat touches the row while the rows execute, and any failure marks the batch failed
    pub async fn run(&self, run: &BatchRun) {
        tokio::select! {
            result = self.execute_run(run) => {
                if let Err(error) = result {
                    tracing::error!("LiteLLM-executed batch {} failed: {}", run.unified_batch_id, error);
                    let update = BatchUpdate {
                        errors: Some(failure_errors("internal_error", &error.to_string())),
                        output_file_id: None,
                        error_file_id: None,
                        request_counts: None,
                    };
                    if let Err(advance_error) = self
                        .advance(run, TransitionStatus::Failed, &update)
                        .await
                    {
                        tracing::error!(
                            "LiteLLM-executed batch {} could not be marked failed: {}",
                            run.unified_batch_id,
                            advance_error
                        );
                    }
                }
            }
            () = async {
                loop {
                    tokio::time::sleep(self.settings.heartbeat).await;
                    if let Err(error) = self.touch(run).await {
                        tracing::warn!(
                            "LiteLLM-executed batch {} heartbeat failed: {}",
                            run.unified_batch_id,
                            error
                        );
                    }
                }
            } => {}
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
            .map_err(RunnerError::Store)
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
            output_file_id: Some(output_file_id),
            error_file_id: Some(error_file_id),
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
                .map_err(RunnerError::Store)?
            else {
                return Err(RunnerError::MissingBatch {
                    batch_id: run.unified_batch_id.clone(),
                });
            };
            let current_status = status_name(current.status);
            if TERMINAL_STATUSES.contains(&current_status) {
                return Ok(None);
            }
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
                .map_err(RunnerError::Store)?
            {
                return Ok(Some(updated.status));
            }
        }
    }

    // _run_row and the gather: one stop-watch check per line at slot acquisition, then a bounded wait
    async fn run_rows(
        &self,
        run: &BatchRun,
    ) -> Result<Vec<Option<ResultRow>>, RunnerError<Store, Files, Storage, Uploader>> {
        let loader = StatusWatch {
            store: self.deps.store,
            batch_id: &run.unified_batch_id,
            failure: Mutex::new(None),
        };
        let mut watch = StopWatch::new(CANCEL_POLL_SECONDS);
        let mut lines = run.lines.iter().enumerate();
        let mut in_flight = FuturesUnordered::new();
        let mut finished: BTreeMap<usize, Option<ResultRow>> = BTreeMap::new();
        loop {
            while in_flight.len() < self.settings.concurrency {
                let Some((index, line)) = lines.next() else {
                    break;
                };
                let stopped = watch
                    .stopped(self.deps.clock.monotonic_seconds(), &loader)
                    .await;
                let failure = loader
                    .failure
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take();
                if let Some(error) = failure {
                    return Err(RunnerError::Store(error));
                }
                if stopped {
                    finished.insert(index, None);
                    continue;
                }
                let remaining = self
                    .deps
                    .clock
                    .wall_time()
                    .seconds
                    .mul_add(-1.0_f64, run.deadline);
                in_flight.push(self.run_row(run, line, remaining));
            }
            if in_flight.is_empty() {
                break;
            }
            let Some((index, outcome)) = in_flight.next().await else {
                break;
            };
            finished.insert(index, outcome?);
        }
        Ok(finished.into_values().collect())
    }

    async fn run_row(
        &self,
        run: &BatchRun,
        line: &BatchInputLine,
        remaining: f64,
    ) -> Result<Option<ResultRow>, RunnerError<Store, Files, Storage, Uploader>> {
        let expired = ResultRow::Expired(ExpiredRow {
            custom_id: line.custom_id.clone(),
        });
        if remaining <= 0.0_f64 {
            return Ok(Some(expired));
        }
        let limit = Duration::try_from_secs_f64(remaining).unwrap_or(Duration::MAX);
        let Ok(outcome) = tokio::time::timeout(limit, self.row_outcome(run, line)).await else {
            return Ok(Some(expired));
        };
        outcome.map(|row| Some(ResultRow::Outcome(row)))
    }

    // _row_outcome: whatever the dispatch raises becomes the row's error line, never a crashed batch
    async fn row_outcome(
        &self,
        run: &BatchRun,
        line: &BatchInputLine,
    ) -> Result<RowOutcome, RunnerError<Store, Files, Storage, Uploader>> {
        let dispatched = self.dispatch(run, line).await;
        let (status_code, body, succeeded) = match dispatched {
            Ok(body) => (200, body, true),
            Err(failure) => {
                let error = row_error(&failure);
                let encoded = serde_json::to_vec(&error.body)
                    .map_err(|source| RunnerError::Encode { source })?;
                let body: JsonObject = serde_json::from_slice(&encoded)
                    .map_err(|source| RunnerError::Encode { source })?;
                (error.status_code, body, false)
            }
        };
        Ok(RowOutcome {
            custom_id: line.custom_id.clone(),
            status_code,
            body,
            succeeded,
        })
    }

    // _dispatch and _router_call: the row body plus model, its metadata and disable_fallbacks
    async fn dispatch(
        &self,
        run: &BatchRun,
        line: &BatchInputLine,
    ) -> Result<JsonObject, RowFailure> {
        let router: &dyn BatchRouter = self.deps.router;
        let method = RouterMethod::for_endpoint(run.endpoint);
        if !router.supports(method) {
            return Err(RowFailure {
                status_code: None,
                error_type: "TypeError".to_owned(),
                message: format!("the router has no callable for {}", run.endpoint.as_str()),
            });
        }
        let metadata = match row_metadata(run) {
            Ok(metadata) => metadata,
            Err(source) => {
                return Err(RowFailure {
                    status_code: None,
                    error_type: "TypeError".to_owned(),
                    message: source.to_string(),
                });
            }
        };
        let mut params = line.body.clone();
        params.insert("model".to_owned(), Json::Text(run.model.clone()));
        params.insert("metadata".to_owned(), Json::Object(metadata));
        params.insert("disable_fallbacks".to_owned(), Json::Bool(true));
        match router.dispatch(method, &params).await {
            Ok(answer) => match response_body(&answer) {
                Ok(body) => Ok(body),
                Err(error) => Err(RowFailure {
                    status_code: None,
                    error_type: error.error_type().to_owned(),
                    message: error.to_string(),
                }),
            },
            Err(failure) => Err(failure),
        }
    }
}

// The status loader _StopWatch awaits; a store failure leaves the watch unstopped and is raised after it returns
struct StatusWatch<'scan, Store>
where
    Store: BatchStore,
{
    store: &'scan Store,
    batch_id: &'scan str,
    failure: Mutex<Option<Store::Error>>,
}

#[async_trait]
impl<'scan, Store> BatchStatusLoader for StatusWatch<'scan, Store>
where
    Store: BatchStore,
{
    async fn load_status(&self) -> Option<String> {
        match self.store.load_status(self.batch_id).await {
            Ok(status) => status,
            Err(error) => {
                let mut slot = self
                    .failure
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                *slot = Some(error);
                None
            }
        }
    }
}
