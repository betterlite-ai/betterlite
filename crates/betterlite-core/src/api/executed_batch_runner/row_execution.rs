use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use futures_util::stream::{FuturesUnordered, StreamExt as _};
use tokio::time::timeout;

use crate::api::executed_batch_input::BatchInputLine;
use crate::api::executed_batch_input::row::{
    ExpiredRow, ResultRow, RowFailure, RowOutcome, response_body, row_error,
};
use crate::api::executed_batch_input::transition::{BatchStatusLoader, StopWatch};

use super::error::RunnerError;
use super::ports::{
    BatchRouter, BatchStore, InputFileStorage, ManagedBatchFiles, ResultFileUploader, RouterMethod,
};
use super::rows::row_metadata;
use super::runner::ExecutedBatchRunner;
use super::{BatchRun, CANCEL_POLL_SECONDS};

impl<Store, Files, Storage, Uploader> ExecutedBatchRunner<'_, Store, Files, Storage, Uploader>
where
    Store: BatchStore,
    Files: ManagedBatchFiles,
    Storage: InputFileStorage,
    Uploader: ResultFileUploader,
{
    // _run_row: check status before each slot, bound in-flight rows, and restore input order
    pub(super) async fn run_rows(
        &self,
        run: &BatchRun,
    ) -> Result<Vec<Option<ResultRow>>, RunnerError<Store, Files, Storage, Uploader>> {
        let loader = StatusWatch {
            store: self.deps.store,
            batch_id: &run.unified_batch_id,
            failure: Mutex::new(None),
        };
        let mut watch = StopWatch::new(CANCEL_POLL_SECONDS);
        let mut in_flight = FuturesUnordered::new();
        let mut finished: BTreeMap<usize, Option<ResultRow>> = BTreeMap::new();
        for (index, line) in run.lines.iter().enumerate() {
            let stopped = watch
                .stopped(self.deps.clock.monotonic_seconds(), &loader)
                .await;
            let failure = loader.take_failure();
            if let Some(error) = failure {
                return Err(RunnerError::<Store, Files, Storage, Uploader>::Store(error));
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
            in_flight.push(async move { (index, self.run_row(run, line, remaining).await) });
            if in_flight.len() >= self.settings.concurrency
                && let Some((completed_index, outcome)) = in_flight.next().await
            {
                finished.insert(completed_index, outcome?);
            }
        }
        while let Some((index, outcome)) = in_flight.next().await {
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
        let Ok(outcome) = timeout(limit, self.row_outcome(run, line)).await else {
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
                let encoded = serde_json::to_vec(&error.body).map_err(|source| RunnerError::<
                    Store,
                    Files,
                    Storage,
                    Uploader,
                >::Encode {
                    source,
                })?;
                let body: JsonObject =
                    serde_json::from_slice(&encoded).map_err(|source| RunnerError::<
                        Store,
                        Files,
                        Storage,
                        Uploader,
                    >::Encode {
                        source,
                    })?;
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

impl<Store> StatusWatch<'_, Store>
where
    Store: BatchStore,
{
    fn take_failure(&self) -> Option<Store::Error> {
        self.failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

#[async_trait]
impl<Store> BatchStatusLoader for StatusWatch<'_, Store>
where
    Store: BatchStore,
{
    async fn load_status(&self) -> Option<String> {
        match self.store.load_status(self.batch_id).await {
            Ok(status) => status,
            Err(error) => {
                let mut slot = self.failure.lock().unwrap_or_else(PoisonError::into_inner);
                *slot = Some(error);
                None
            }
        }
    }
}
