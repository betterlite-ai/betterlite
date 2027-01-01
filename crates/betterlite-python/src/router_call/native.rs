pub(super) mod prices;
pub(super) mod video_usage;
use std::sync::Arc;

use crate::responses::session::SessionState;
use betterlite_config::loader::startup::process_environment;
use betterlite_core::api::compression_interception::cache::system_now;
use betterlite_router::routing_value_store::Clock;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_router_ports::router_caches::RouterCaches;
use betterlite_router_ports::router_caches::attempts::{AttemptLeg, DeploymentCallbacks};
use betterlite_router_ports::router_caches::generic_attempts::{
    ExecutorCallbacks, MessagesCallbacks,
};
use betterlite_router_ports::router_caches::scheduler::request_scheduler;
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_completion::types::{AsyncAnswer, SyncAnswer};
use betterlite_sdk::router_completion::{RouterCompletion, RouterCompletionParts};
use betterlite_sdk::router_generic::RouterGeneric;
use betterlite_sdk::router_generic::messages_stream::MessagesStream;
use betterlite_sdk::router_single_calls::support::JsonStream;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyString};
use pyo3_async_runtimes::tokio::{future_into_py, get_runtime};

use crate::completion::ports::{RegisteredPrices, SystemClock, TokioSleeper};
use crate::completion::setup::outbound_client;
use crate::responses::tool_calls::NativeToolCalls;

use super::assembly::{Assembled, AssemblyInput, assemble};
use super::convert::{
    ConvertError, NativeErrorPayload, OBJECT, REQUEST, VALUE_ERROR, batch_answer, generic_request,
    object_text,
};
use super::endpoints::provider::{relay::install, text_stream::caller_error};
use super::endpoints::{Services, request::check_size};
use super::error::native;
use super::messages_stream::NativeRouterMessagesStream;
use super::settings;
use super::streams::{ChatSource, NativeRouterChatStream};
const UNSUPPORTED_PASSTHROUGH: &str =
    "the call type answered an HTTP passthrough reply the router bridge cannot carry";
#[pyclass(module = "betterlite._native")]
pub(crate) struct NativeRouter {
    #[pyo3(get)]
    registration: prices::Registration,
    _router: Arc<ProxyRouter>,
    // Compaction keeps weak links to the original generic router and its completion parts.
    _summary: Arc<RouterGeneric>,
    pub(super) caches: RouterCaches,
    completion: Arc<RouterCompletion>,
    pub(super) generic: Arc<RouterGeneric>,
    pub(super) endpoints: Services,
    pub(super) session: Arc<SessionState>,
    _sleeper: TokioSleeper,
}

#[pymethods]
impl NativeRouter {
    #[new]
    #[cfg_attr(test, mutants::skip)]
    #[pyo3(signature = (settings_json, tool_calls, prices=None))]
    fn new(
        settings_json: &str,
        tool_calls: PyRef<'_, NativeToolCalls>,
        prices: Option<&Bound<'_, RegisteredPrices>>,
    ) -> PyResult<Self> {
        let views = Arc::new(tool_calls.clone());
        drop(tool_calls);
        let parsed = settings::parse_with_environment(settings_json, process_environment())?;
        let client = outbound_client(&parsed.environment)
            .map_err(|error| native(NativeErrorPayload::plain("Exception", error.to_string())))?;
        let wall: Clock = Arc::new(system_now);
        let caches = RouterCaches::new(&parsed.config, None, Arc::clone(&wall))
            .map_err(|error| native(NativeErrorPayload::plain("Exception", error.to_string())))?;
        let scheduler = request_scheduler(&parsed.config, None, wall)
            .map_err(|error| native(NativeErrorPayload::plain("Exception", error.to_string())))?;
        let assembled = assemble(AssemblyInput {
            pricing: prices.map_or_else(Arc::default, |value| Arc::clone(&value.get().registry)),
            config: parsed,
            client,
            caches: caches.clone(),
            tool_calls: views,
            scheduler,
            clock: Arc::new(SystemClock::new()),
            runtime: get_runtime().handle().clone(),
        })
        .map_err(|error| native(NativeErrorPayload::plain("Exception", error.to_string())))?;
        from_assembled(assembled, caches)
    }
    #[cfg_attr(test, mutants::skip)]
    fn completion(&self, py: Python<'_>, request: &str) -> PyResult<Py<PyAny>> {
        let arguments = object_text(request, REQUEST, OBJECT)?;
        let completion = Arc::clone(&self.completion);
        let outcome =
            py.detach(move || get_runtime().block_on(completion.completion(arguments, None, None)));
        let answer =
            outcome.map_err(|error| native(NativeErrorPayload::from_router_error(&error)))?;
        sync_answer(py, answer)
    }
    #[cfg_attr(test, mutants::skip)]
    fn acompletion<'py>(&self, py: Python<'py>, request: &str) -> PyResult<Bound<'py, PyAny>> {
        let arguments = object_text(request, REQUEST, OBJECT)?;
        let completion = Arc::clone(&self.completion);
        future_into_py(py, async move {
            let answer = completion
                .acompletion(arguments, None, None)
                .await
                .map_err(|error| native(NativeErrorPayload::from_router_error(&error)))?;
            Python::attach(|attached| async_answer(attached, answer))
        })
    }
    #[cfg_attr(test, mutants::skip)]
    fn anthropic_messages<'py>(
        &self,
        py: Python<'py>,
        request: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        check_size(request)?;
        let arguments = object_text(request, REQUEST, OBJECT)?;
        let generic = Arc::clone(&self.generic);
        future_into_py(py, async move {
            let outcome = generic
                .anthropic_messages(arguments)
                .await
                .map_err(|error| native(NativeErrorPayload::from_generic_error(&error)))?;
            Python::attach(|attached| generic_answer(attached, outcome))
        })
    }
    #[cfg_attr(test, mutants::skip)]
    fn generic_call<'py>(&self, py: Python<'py>, request: &str) -> PyResult<Bound<'py, PyAny>> {
        check_size(request)?;
        let call = generic_request(request)?;
        let name = call.call_type.as_str();
        let text = matches!(name, "text_completion" | "atext_completion");
        let direct_sdk = matches!(
            name,
            "acreate_batch" | "aretrieve_batch" | "acancel_batch" | "acreate_file" | "moderation"
        );
        let generic = Arc::clone(&self.generic);
        let session = Arc::clone(&self.session);
        future_into_py(py, async move {
            let failed =
                |error| native(NativeErrorPayload::from_endpoint_error(&error, direct_sdk));
            let outcome = generic.generic_call(call).await.map_err(failed)?;
            if text && let GenericOutcome::Stream(stream) = outcome {
                let answer = AsyncAnswer::Stream(Box::new(JsonStream(stream)));
                let result = JsonStream::collect_text(answer).await;
                let body = result.map_err(|err| failed(caller_error(err, &session.redactor)))?;
                return Python::attach(|ctx| generic_answer(ctx, GenericOutcome::Json(*body)));
            }
            Python::attach(|attached| generic_answer(attached, outcome))
        })
    }
    #[pyo3(name = "batch_one_model_multiple_requests")]
    #[cfg_attr(test, mutants::skip)]
    fn batch_multi<'py>(&self, py: Python<'py>, request: &str) -> PyResult<Bound<'py, PyAny>> {
        let arguments = object_text(request, REQUEST, OBJECT)?;
        let completion = Arc::clone(&self.completion);
        future_into_py(py, async move {
            let answers = completion
                .batch_one_model_multiple_requests(&arguments, None, None)
                .await
                .map_err(|error| native(NativeErrorPayload::from_router_error(&error)))?;
            batch_answer(&answers).map_err(PyErr::from)
        })
    }
    #[cfg_attr(test, mutants::skip)]
    fn batch_fastest_response<'py>(
        &self,
        py: Python<'py>,
        request: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        let arguments = object_text(request, REQUEST, OBJECT)?;
        let completion = Arc::clone(&self.completion);
        future_into_py(py, async move {
            let answer = completion
                .batch_fastest_response(&arguments, None, None)
                .await
                .map_err(|error| native(NativeErrorPayload::from_router_error(&error)))?;
            Python::attach(|attached| async_answer(attached, answer))
        })
    }
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn sync_answer(py: Python<'_>, answer: SyncAnswer) -> PyResult<Py<PyAny>> {
    match answer {
        SyncAnswer::Response(body) => {
            let text = serde_json::to_string(body.as_ref())
                .map_err(|source| ConvertError::Encode { source })?;
            Ok(PyString::new(py, &text).into_any().unbind())
        }
        SyncAnswer::Stream(stream) => {
            Ok(Py::new(py, NativeRouterChatStream::from(ChatSource::Sync(stream)))?.into_any())
        }
    }
}
#[cfg_attr(test, mutants::skip)]
pub(super) fn async_answer(py: Python<'_>, answer: AsyncAnswer) -> PyResult<Py<PyAny>> {
    match answer {
        AsyncAnswer::Response(body) => {
            let text = serde_json::to_string(body.as_ref())
                .map_err(|source| ConvertError::Encode { source })?;
            Ok(PyString::new(py, &text).into_any().unbind())
        }
        AsyncAnswer::Stream(stream) => {
            Ok(Py::new(py, NativeRouterChatStream::from(ChatSource::Async(stream)))?.into_any())
        }
    }
}
#[cfg_attr(test, mutants::skip)]
pub(super) fn generic_answer(py: Python<'_>, outcome: GenericOutcome) -> PyResult<Py<PyAny>> {
    match outcome {
        GenericOutcome::Json(body) => {
            let text =
                serde_json::to_string(&body).map_err(|source| ConvertError::Encode { source })?;
            Ok(PyString::new(py, &text).into_any().unbind())
        }
        GenericOutcome::Stream(stream) => {
            let handle = Py::new(
                py,
                NativeRouterMessagesStream::from(MessagesStream::new(stream)),
            )?;
            Ok(handle.into_any())
        }
        GenericOutcome::Bytes(bytes) => Ok(PyBytes::new(py, &bytes).into_any().unbind()),
        GenericOutcome::Http(_reply) => Err(native(NativeErrorPayload::plain(
            VALUE_ERROR,
            String::from(UNSUPPORTED_PASSTHROUGH),
        ))),
    }
}
pub(super) fn with_callbacks(assembled: &Assembled, caches: &RouterCaches) -> RouterCompletion {
    let base = &assembled.completion;
    let parts = &base.parts;
    let source = &assembled.endpoints.source;
    let wrap = |inner: &Arc<dyn CallTarget>, leg| {
        let target = DeploymentCallbacks::new(Arc::clone(inner), source, caches, &parts.clock, leg);
        Arc::new(target)
    };
    let observed = RouterCompletionParts {
        api_base: Arc::clone(&parts.api_base),
        routing: Arc::clone(&parts.routing),
        stamps: Arc::clone(&parts.stamps),
        fallbacks: Arc::clone(&parts.fallbacks),
        helpers: Arc::clone(&parts.helpers),
        streams: Arc::clone(&parts.streams),
        reasoning: Arc::clone(&parts.reasoning),
        compaction: Arc::clone(&parts.compaction),
        scheduler: Arc::clone(&parts.scheduler),
        metrics: Arc::clone(&parts.metrics),
        clients: Arc::clone(&parts.clients),
        prompts: Arc::clone(&parts.prompts),
        silent: parts.silent.clone(),
        clock: Arc::clone(&parts.clock),
        metadata: Arc::clone(&parts.metadata),
        bridge: Arc::clone(&parts.bridge),
        async_target: wrap(&parts.async_target, AttemptLeg::Async),
        sync_target: wrap(&parts.sync_target, AttemptLeg::Sync),
    };
    RouterCompletion {
        parts: Arc::new(observed),
        settings: Arc::clone(&base.settings),
        counters: Arc::clone(&base.counters),
    }
}
pub(super) fn from_assembled(mut built: Assembled, caches: RouterCaches) -> PyResult<NativeRouter> {
    install(&mut built, &caches)
        .map_err(|error| native(NativeErrorPayload::from_generic_error(&error)))?;
    let completion = with_callbacks(&built, &caches);
    let parts = &mut built.endpoints.parts;
    parts.completion = completion.clone();
    let clock = &completion.parts.clock;
    let source = &built.endpoints.source;
    let inner = Arc::clone(&parts.messages);
    let messages = MessagesCallbacks::new(inner, source, &caches, clock, AttemptLeg::Async);
    parts.messages = Arc::new(messages);
    let mut entries = ExecutorCallbacks::wrap(&built.endpoints.entries, |_, executor| {
        ExecutorCallbacks::new(executor, source, &caches, clock, AttemptLeg::Async)
    });
    video_usage::install(parts, &mut entries, &built.router, &caches);
    let generic = RouterGeneric::new(parts.clone(), entries)
        .map_err(|error| native(NativeErrorPayload::plain(VALUE_ERROR, error.to_string())))?;
    Ok(NativeRouter {
        registration: prices::Registration {
            router: completion.clone(),
            target: built.target,
        },
        completion: Arc::new(completion),
        endpoints: built.endpoints,
        _router: built.router,
        generic: Arc::new(generic),
        _summary: built.generic,
        caches,
        session: built.session,
        _sleeper: TokioSleeper,
    })
}
