mod request;
mod tests;

use std::sync::Arc;

use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_batch_calls::RouterBatchCalls;
use betterlite_sdk::router_batch_retrieve::BatchRetrieveError;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_types::RouterCallTypes;
use betterlite_sdk::router_completion::types::{AsyncAnswer, AttemptScope};
use betterlite_sdk::router_single_calls::AsyncCall::{
    AdapterCompletion, Embedding, ImageGeneration, Rerank, Speech, TextCompletion, Transcription,
};
use betterlite_sdk::router_single_calls::{
    AsyncCall, BatchAnswers, BlockingCall, RouterSingleCalls,
};
use pyo3::prelude::*;
use pyo3_async_runtimes::tokio::{future_into_py, get_runtime};

use self::request::{Call, Request, Routed};
use super::convert::{ConvertError, NativeErrorPayload, VALUE_ERROR};
use super::error::native;
use super::native::{async_answer, generic_answer, sync_answer};

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error(transparent)]
    Convert(#[from] ConvertError),
    #[error(transparent)]
    Call(#[from] GenericError),
    #[error(transparent)]
    Retrieve(#[from] BatchRetrieveError),
}

impl From<Error> for PyErr {
    #[cfg_attr(test, mutants::skip)]
    fn from(error: Error) -> Self {
        let payload = match error {
            Error::Convert(conversion) => return Self::from(conversion),
            Error::Call(call) | Error::Retrieve(BatchRetrieveError::Attempt(call)) => {
                NativeErrorPayload::from_generic_error(&call)
            }
            Error::Retrieve(BatchRetrieveError::Models(models)) => {
                NativeErrorPayload::from_router_error(&models.0)
            }
            Error::Retrieve(BatchRetrieveError::Healthy(healthy)) => {
                NativeErrorPayload::from_router_error(&healthy.0)
            }
            Error::Retrieve(
                other @ (BatchRetrieveError::Empty
                | BatchRetrieveError::NoBatch
                | BatchRetrieveError::MissingModel(_)),
            ) => NativeErrorPayload::plain("Exception", other.to_string()),
        };
        native(payload)
    }
}

#[pyclass(module = "betterlite._native")]
struct NativeRouterEndpoints {
    single: Arc<RouterSingleCalls>,
    batch: Arc<RouterBatchCalls>,
    factory: Arc<RouterCallTypes>,
}

#[pymethods]
impl NativeRouterEndpoints {
    #[cfg_attr(test, mutants::skip)]
    fn call(&self, py: Python<'_>, call_type: &str, request: &str) -> PyResult<Py<PyAny>> {
        let parsed = Request::parse(call_type, request)?;
        py.detach(|| get_runtime().block_on(self.run(parsed)))
    }

    #[cfg_attr(test, mutants::skip)]
    fn acall<'py>(
        &self,
        py: Python<'py>,
        call_type: &str,
        request: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        let parsed = Request::parse(call_type, request)?;
        let calls = Self {
            single: Arc::clone(&self.single),
            batch: Arc::clone(&self.batch),
            factory: Arc::clone(&self.factory),
        };
        future_into_py(py, async move { calls.run(parsed).await })
    }
}

impl NativeRouterEndpoints {
    #[cfg_attr(test, mutants::skip)]
    async fn run(&self, request: Request) -> PyResult<Py<PyAny>> {
        let Request { call, args } = request;
        match call {
            Call::Embedding(model, input) => {
                self.sync(&model, BlockingCall::Embedding(input), args)
                    .await
            }
            Call::Image(model, prompt) => {
                self.sync(&model, BlockingCall::ImageGeneration(&prompt), args)
                    .await
            }
            Call::Text(model, prompt) => {
                self.sync(&model, BlockingCall::TextCompletion(&prompt), args)
                    .await
            }
            Call::Aembedding(model, input) => self.send(&model, Embedding(input), args).await,
            Call::Aimage(model, prompt) => self.send(&model, ImageGeneration(&prompt), args).await,
            Call::Atext(model, prompt) => self.send(&model, TextCompletion(&prompt), args).await,
            Call::Rerank(model) => self.send(&model, Rerank, args).await,
            Call::Transcribe(model, file) => self.send(&model, Transcription(file), args).await,
            Call::Speech(model, input, voice) => {
                let speech = Speech {
                    input: &input,
                    voice: voice.as_deref(),
                };
                self.send(&model, speech, args).await
            }
            Call::Adapter(model, id) => self.send(&model, AdapterCompletion(&id), args).await,
            Call::Routed(other) => {
                let outcome = self.route(other, args).await?;
                Python::attach(|py| generic_answer(py, outcome))
            }
        }
    }

    #[cfg_attr(test, mutants::skip)]
    async fn route(&self, call: Routed, args: RequestMap) -> Result<GenericOutcome, Error> {
        let outcome = match call {
            Routed::Chat(models, messages) => {
                let answers = self
                    .single
                    .abatch_completion(&models, messages, &args)
                    .await?;
                GenericOutcome::Json(batch_json(answers)?)
            }
            Routed::Batch(kind, model) => self.batch.batch_call(kind, &model, args).await?,
            Routed::Vector(model) => {
                self.batch
                    .avector_store_create(model.as_deref(), args)
                    .await?
            }
            Routed::Retrieve(model) => {
                GenericOutcome::Json(self.batch.aretrieve_batch(model.as_deref(), args).await?)
            }
            Routed::List(model) => {
                GenericOutcome::Json(self.batch.alist_batches(&model, &args).await?)
            }
            Routed::Factory(kind) => self.factory.call(kind.as_str(), args).await?,
        };
        Ok(outcome)
    }

    #[cfg_attr(test, mutants::skip)]
    async fn sync(
        &self,
        model: &str,
        call: BlockingCall<'_>,
        args: RequestMap,
    ) -> PyResult<Py<PyAny>> {
        let answer = self
            .single
            .blocking_call(model, call, args)
            .await
            .map_err(Error::Call)?;
        Python::attach(|py| sync_answer(py, answer))
    }

    #[cfg_attr(test, mutants::skip)]
    async fn send(
        &self,
        model: &str,
        call: AsyncCall<'_>,
        args: RequestMap,
    ) -> PyResult<Py<PyAny>> {
        let scope = AttemptScope::default();
        let answer = self
            .single
            .async_call(model, call, args, &scope)
            .await
            .map_err(Error::Call)?;
        Python::attach(|py| async_answer(py, answer))
    }
}

fn batch_json(answers: BatchAnswers) -> Result<Json, ConvertError> {
    match answers {
        BatchAnswers::Single(items) => item_list(items),
        BatchAnswers::Grouped(groups) => groups
            .into_iter()
            .map(item_list)
            .collect::<Result<Vec<_>, _>>()
            .map(Json::List),
    }
}

fn item_list(items: Vec<Result<AsyncAnswer, GenericError>>) -> Result<Json, ConvertError> {
    let mut values = Vec::with_capacity(items.len());
    for item in items {
        let payload = match item {
            Ok(AsyncAnswer::Response(body)) => {
                values.push(*body);
                continue;
            }
            Ok(AsyncAnswer::Stream(_stream)) => NativeErrorPayload::plain(
                VALUE_ERROR,
                String::from("a batch item cannot answer with a stream"),
            ),
            Err(error) => NativeErrorPayload::from_generic_error(&error),
        };
        values.push(payload.error_item()?);
    }
    Ok(Json::List(values))
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<NativeRouterEndpoints>()?;
    Ok(())
}
