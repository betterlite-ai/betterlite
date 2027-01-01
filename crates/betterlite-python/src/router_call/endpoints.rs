pub(super) mod destination;
pub(super) mod provider;
pub(super) mod request;
mod tests;
mod wiring;
use self::provider::text_stream::{caller_error, chat_handoff, prepare_chat};
use self::provider::{relay::Relay, text_options, text_reply};
use self::request::{Call, Request, Routed};
use super::convert::{ConvertError, NativeErrorPayload, VALUE_ERROR};
use super::error::native;
use super::native::video_usage::COMPLETE_TEXT_STREAM;
use super::native::{NativeRouter, async_answer, generic_answer, sync_answer};
use super::streams::{ChatSource, NativeRouterChatStream, TextSource};
use betterlite_core::api::passthrough_call::PassthroughBody;
use betterlite_models::decisions::Json;
use betterlite_redact::secret::Redactor;
use betterlite_router_ports::completion_ports::clients::ASYNC_TEXT_ATTEMPT;
use betterlite_router_ports::completion_ports::fallbacks::FallbacksConfig;
use betterlite_router_ports::router_source::RouterSource;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_batch_calls::{BatchCall, RouterBatchCalls};
use betterlite_sdk::router_batch_retrieve::BatchRetrieveError as Retrieve;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_types::ports::Executor;
use betterlite_sdk::router_call_types::{RouterCallType, RouterCallTypes};
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_sdk::router_completion::types::RouterError;
use betterlite_sdk::router_completion::types::{AsyncAnswer, AttemptScope, SyncAnswer};
use betterlite_sdk::router_generic::RouterGenericParts;
use betterlite_sdk::router_single_calls::AsyncCall::{
    AdapterCompletion, Embedding, ImageGeneration, Rerank, Speech, TextCompletion, Transcription,
};
use betterlite_sdk::router_single_calls::{
    AsyncCall, BatchAnswers, BlockingCall as Sync, RouterSingleCalls, support::JsonStream,
};
use pyo3::prelude::*;
use pyo3_async_runtimes::tokio::{future_into_py, get_runtime};
use std::sync::Arc;
#[derive(Debug, thiserror::Error)]
enum Error {
    #[error(transparent)]
    Convert(#[from] ConvertError),
    #[error(transparent)]
    Call(#[from] GenericError),
    // boxed, since the router error it can hold would push every Result of this module past result_large_err's limit
    #[error(transparent)]
    Retrieve(Box<Retrieve>),
}
impl From<Retrieve> for Error {
    fn from(source: Retrieve) -> Self {
        Self::Retrieve(Box::new(source))
    }
}
impl From<Error> for PyErr {
    #[cfg_attr(test, mutants::skip)]
    fn from(error: Error) -> Self {
        error.into_exception(false)
    }
}
impl Error {
    #[cfg_attr(test, mutants::skip)]
    fn into_exception(self, direct_sdk: bool) -> PyErr {
        let payload = match self {
            Self::Convert(conversion) => return PyErr::from(conversion),
            Self::Call(call) => NativeErrorPayload::from_endpoint_error(&call, direct_sdk),
            Self::Retrieve(retrieve) => match *retrieve {
                Retrieve::Attempt(call) => {
                    NativeErrorPayload::from_endpoint_error(&call, direct_sdk)
                }
                Retrieve::Models(models) => NativeErrorPayload::from_router_error(&models.0),
                Retrieve::Healthy(healthy) => NativeErrorPayload::from_router_error(&healthy.0),
                other @ (Retrieve::Empty | Retrieve::NoBatch | Retrieve::MissingModel(_)) => {
                    NativeErrorPayload::plain("Exception", other.to_string())
                }
            },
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
struct NativeRouterEndpoints(Endpoints);
struct Endpoints {
    redactor: Redactor,
    completion: RouterCompletion,
    single: Arc<RouterSingleCalls>,
    blocking: RouterSingleCalls,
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
        py.detach(|| {
            let parsed = self.0.parse(call_type, request)?;
            get_runtime().block_on(self.0.run(parsed))
        })
    }
    fn acall<'py>(
        slf: Py<Self>,
        py: Python<'py>,
        call_type: &str,
        request: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        future_into_py(py, {
            let parsed = py.detach(|| slf.get().0.parse(call_type, request))?;
            async move { slf.get().0.run(parsed).await }
        })
    }
}
#[cfg_attr(test, mutants::skip)]
impl Endpoints {
    fn parse(&self, name: &str, text: &str) -> Result<Request, Error> {
        if name != "abatch_completion" {
            self.factory.executors.executor(name)?;
        }
        Request::parse(name, text)
    }
    async fn run(&self, request: Request) -> PyResult<Py<PyAny>> {
        let Request { call, args } = request;
        let single = &self.single;
        let sync = async |model: &str, operation: Sync<'_>, fields| {
            let result = self.blocking.blocking_call(model, operation, fields).await;
            Python::attach(|py| sync_answer(py, result.map_err(Error::Call)?))
        };
        let send = async |model: &str, operation: AsyncCall<'_>, fields| {
            let scope = AttemptScope::default();
            let result = single.async_call(model, operation, fields, &scope).await;
            Python::attach(|py| async_answer(py, result.map_err(Error::Call)?))
        };
        match call {
            Call::Embedding(model, input) => sync(&model, Sync::Embedding(input), args).await,
            Call::Image(model, text) => sync(&model, Sync::ImageGeneration(&text), args).await,
            Call::Text(model, text) => self.text(model, &text, args, false).await,
            Call::Aembedding(model, input) => send(&model, Embedding(input), args).await,
            Call::Aimage(model, prompt) => send(&model, ImageGeneration(&prompt), args).await,
            Call::Atext(model, prompt) => self.text(model, &prompt, args, true).await,
            Call::Rerank(model) => send(&model, Rerank, args).await,
            Call::Transcribe(model, file) => send(&model, Transcription(file), args).await,
            Call::Speech(model, input, voice) => {
                let speech = Speech {
                    input: &input,
                    voice: voice.as_deref(),
                };
                send(&model, speech, args).await
            }
            Call::Adapter(model, id) => send(&model, AdapterCompletion(&id), args).await,
            Call::Routed(other) => self.routed_answer(other, args).await,
        }
    }
    async fn text(
        &self,
        model: String,
        prompt: &str,
        mut args: RequestMap,
        asynchronous: bool,
    ) -> PyResult<Py<PyAny>> {
        text_options::complete_default(&mut args, &self.completion.settings.default_litellm_params);
        let failed = |error| Error::Call(caller_error(error, &self.redactor));
        let (messages, complete) = if asynchronous {
            let scope = AttemptScope::default();
            let call = TextCompletion(prompt);
            let mut routed = args.clone();
            routed.insert(ASYNC_TEXT_ATTEMPT.to_owned(), Json::Bool(true));
            let send = self.single.async_call(&model, call, routed, &scope);
            let answer = send.await.map_err(Error::Call)?;
            if let AsyncAnswer::Response(body) = &answer
                && let Some(handoff) = chat_handoff(body)
            {
                handoff
            } else if !matches!(&answer, AsyncAnswer::Stream(source)
                if source.hidden_params().get(COMPLETE_TEXT_STREAM) == Some(&Json::Bool(true)))
                && let AsyncAnswer::Stream(source) = answer
            {
                let text = ChatSource::Text(Box::new(TextSource(source, self.redactor.clone())));
                let live = NativeRouterChatStream::from(text);
                return Python::attach(|py| Ok(Py::new(py, live)?.into_any()));
            } else {
                let body = JsonStream::collect_text(answer).await.map_err(failed)?;
                return Python::attach(|py| async_answer(py, AsyncAnswer::Response(body)));
            }
        } else {
            let call = Sync::TextCompletion(prompt);
            let pending = self.blocking.blocking_call(&model, call, args.clone());
            let answer = pending.await.map_err(failed)?;
            if let SyncAnswer::Response(body) = &answer
                && let Some(handoff) = chat_handoff(body)
            {
                handoff
            } else {
                return Python::attach(|py| sync_answer(py, answer));
            }
        };
        self.chat_text(args, model, messages, complete).await
    }
    async fn chat_text(
        &self,
        mut args: RequestMap,
        model: String,
        messages: Json,
        complete: bool,
    ) -> PyResult<Py<PyAny>> {
        prepare_chat(&mut args, model, messages);
        let routed = self.completion.acompletion(args, None, None).await;
        let answer =
            routed.map_err(|error| native(NativeErrorPayload::from_router_error(&error)))?;
        let finished = text_reply::finish_chat(answer, complete).await?;
        Python::attach(|py| async_answer(py, finished))
    }
    async fn routed_answer(&self, call: Routed, args: RequestMap) -> PyResult<Py<PyAny>> {
        let responses = matches!(
            call,
            Routed::Factory(RouterCallType::Responses | RouterCallType::Aresponses)
        );
        let direct_sdk = matches!(
            call,
            Routed::Batch(BatchCall::Create | BatchCall::Cancel | BatchCall::File, _)
                | Routed::Retrieve(_)
                | Routed::Factory(RouterCallType::Moderation)
        );
        let outcome = self
            .route(call, args)
            .await
            .map_err(|error| error.into_exception(direct_sdk))?;
        Python::attach(|py| {
            if responses && let GenericOutcome::Stream(source) = outcome {
                return async_answer(py, AsyncAnswer::Stream(Box::new(JsonStream(source))));
            }
            generic_answer(py, outcome)
        })
    }
    async fn route(&self, call: Routed, args: RequestMap) -> Result<GenericOutcome, Error> {
        let batch = &self.batch;
        let mut outcome = match call {
            Routed::Chat(models, messages) => {
                let (single, scope) = (&self.single, AttemptScope::default());
                let answers = single.abatch_completion(&models, messages, &args, &scope);
                GenericOutcome::Json(batch_json(answers.await?)?)
            }
            Routed::Batch(kind, model) => batch.batch_call(kind, &model, args).await?,
            Routed::Vector(model) => batch.avector_store_create(model.as_deref(), args).await?,
            Routed::Retrieve(model) => {
                GenericOutcome::Json(batch.aretrieve_batch(model.as_deref(), args).await?)
            }
            Routed::List(model) => GenericOutcome::Json(batch.alist_batches(&model, &args).await?),
            Routed::Factory(kind) => self.factory.call(kind.as_str(), args).await?,
        };
        if let GenericOutcome::Http(reply) = outcome {
            outcome = match reply.body {
                PassthroughBody::Full(bytes) => GenericOutcome::Bytes(bytes.to_vec()),
                PassthroughBody::Stream(source) => {
                    GenericOutcome::Stream(Box::new(Relay::Http(source)))
                }
            };
        }
        Ok(outcome)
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
fn item_list(items: Vec<Result<AsyncAnswer, RouterError>>) -> Result<Json, ConvertError> {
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
            Err(error) => NativeErrorPayload::from_router_error(&error),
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
