pub(super) mod provider;
mod request;
mod tests;
mod wiring;

use std::sync::Arc;

use self::provider::relay::Relay;
use betterlite_core::api::passthrough_call::PassthroughBody;
use betterlite_models::decisions::Json;
use betterlite_router_ports::completion_ports::fallbacks::FallbacksConfig;
use betterlite_router_ports::router_source::RouterSource;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_batch_calls::RouterBatchCalls;
use betterlite_sdk::router_batch_retrieve::BatchRetrieveError;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_types::RouterCallTypes;
use betterlite_sdk::router_call_types::ports::Executor;
use betterlite_sdk::router_completion::types::{AsyncAnswer, AttemptScope};
use betterlite_sdk::router_generic::RouterGenericParts;
use betterlite_sdk::router_single_calls::AsyncCall::{
    AdapterCompletion, Embedding, ImageGeneration, Rerank, Speech, TextCompletion, Transcription,
};
use betterlite_sdk::router_single_calls::{
    AsyncCall, BatchAnswers, BlockingCall as Sync, RouterSingleCalls,
};
use pyo3::prelude::*;
use pyo3_async_runtimes::tokio::{future_into_py, get_runtime};

use self::request::{Call, Request, Routed};
use super::convert::{ConvertError, NativeErrorPayload, VALUE_ERROR};
use super::error::native;
use super::native::{NativeRouter, async_answer, generic_answer, sync_answer};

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

pub(super) struct Services {
    pub(super) parts: RouterGenericParts,
    pub(super) source: Arc<dyn RouterSource>,
    pub(super) fallbacks: Arc<FallbacksConfig>,
    pub(super) entries: Vec<(String, Executor)>,
}

#[pyclass(frozen, module = "betterlite._native")]
struct NativeRouterEndpoints {
    single: Arc<RouterSingleCalls>,
    batch: Arc<RouterBatchCalls>,
    factory: Arc<RouterCallTypes>,
}

#[cfg_attr(test, mutants::skip)]
#[pymethods]
impl NativeRouterEndpoints {
    #[new]
    fn new(router: &NativeRouter) -> PyResult<Self> {
        router
            .endpoints
            .build(router)
            .map_err(|error| native(NativeErrorPayload::plain(VALUE_ERROR, error.to_string())))
    }

    fn call(&self, py: Python<'_>, call_type: &str, request: &str) -> PyResult<Py<PyAny>> {
        let parsed = self.parse(call_type, request)?;
        py.detach(|| get_runtime().block_on(self.run(parsed)))
    }

    fn acall<'py>(
        slf: Py<Self>,
        py: Python<'py>,
        call_type: &str,
        request: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        let parsed = slf.get().parse(call_type, request)?;
        future_into_py(py, async move { slf.get().run(parsed).await })
    }
}

#[cfg_attr(test, mutants::skip)]
impl NativeRouterEndpoints {
    fn parse(&self, name: &str, text: &str) -> Result<Request, Error> {
        let parsed = Request::parse(name, text)?;
        // Before retries can turn a missing executor into a generic provider error.
        if name != "abatch_completion" {
            self.factory.executors.executor(name)?;
        }
        Ok(parsed)
    }

    async fn run(&self, request: Request) -> PyResult<Py<PyAny>> {
        let Request { call, args } = request;
        match call {
            Call::Embedding(model, input) => self.sync(&model, Sync::Embedding(input), args).await,
            Call::Image(model, text) => self.sync(&model, Sync::ImageGeneration(&text), args).await,
            Call::Text(model, text) => self.sync(&model, Sync::TextCompletion(&text), args).await,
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
                let mut outcome = self.route(other, args).await?;
                if let GenericOutcome::Http(reply) = outcome {
                    outcome = match reply.body {
                        PassthroughBody::Full(bytes) => GenericOutcome::Bytes(bytes.to_vec()),
                        PassthroughBody::Stream(source) => {
                            GenericOutcome::Stream(Box::new(Relay::Http(source)))
                        }
                    };
                }
                Python::attach(|py| generic_answer(py, outcome))
            }
        }
    }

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

    async fn sync(&self, model: &str, call: Sync<'_>, args: RequestMap) -> PyResult<Py<PyAny>> {
        let answer = self
            .single
            .blocking_call(model, call, args)
            .await
            .map_err(Error::Call)?;
        Python::attach(|py| sync_answer(py, answer))
    }

    async fn send(
        &self,
        model: &str,
        call: AsyncCall<'_>,
        args: RequestMap,
    ) -> PyResult<Py<PyAny>> {
        let scope = AttemptScope::default();
        let result = self.single.async_call(model, call, args, &scope).await;
        Python::attach(|py| async_answer(py, result.map_err(Error::Call)?))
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
