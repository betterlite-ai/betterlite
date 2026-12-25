use std::sync::Arc;

use betterlite_config::loader::startup::process_environment;
use betterlite_core::api::compression_interception::cache::system_now;
use betterlite_http::proxy::ProxiedClient;
use betterlite_router::routing_value_store::Clock;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_router_ports::router_caches::RouterCaches;
use betterlite_router_ports::router_caches::scheduler::request_scheduler;
use betterlite_sdk::call_wrapper::ports::WrapperClock;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_sdk::router_completion::types::{AsyncAnswer, SyncAnswer};
use betterlite_sdk::router_generic::RouterGeneric;
use betterlite_sdk::router_generic::messages_stream::MessagesStream;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyString};
use pyo3_async_runtimes::tokio::{future_into_py, get_runtime};

use crate::completion::ports::{SystemClock, TokioSleeper};
use crate::completion::setup::outbound_client;

use super::assembly::{AssemblyInput, assemble};
use super::convert::{
    ConvertError, NativeErrorPayload, OBJECT, REQUEST, VALUE_ERROR, batch_answer, generic_request,
    object_text,
};
use super::error::{convert_error, native};
use super::messages_stream::NativeRouterMessagesStream;
use super::settings;
use super::streams::{ChatSource, NativeRouterChatStream};

const UNSUPPORTED_PASSTHROUGH: &str =
    "the call type answered an HTTP passthrough reply the router bridge cannot carry";

#[pyclass(module = "betterlite._native")]
pub(crate) struct NativeRouter {
    _router: Arc<ProxyRouter>,
    completion: Arc<RouterCompletion>,
    generic: Arc<RouterGeneric>,
    _client: ProxiedClient,
    _clock: Arc<dyn WrapperClock>,
    _sleeper: TokioSleeper,
}

#[pymethods]
impl NativeRouter {
    #[new]
    #[cfg_attr(test, mutants::skip)]
    fn new(settings_json: &str) -> PyResult<Self> {
        let parsed = settings::parse_with_environment(settings_json, process_environment())
            .map_err(convert_error)?;
        let client = outbound_client(&parsed.environment)
            .map_err(|error| native(NativeErrorPayload::plain("Exception", error.to_string())))?;
        let wall: Clock = Arc::new(system_now);
        let caches = RouterCaches::new(&parsed.config, None, Arc::clone(&wall))
            .map_err(|error| native(NativeErrorPayload::plain("Exception", error.to_string())))?;
        let scheduler = request_scheduler(&parsed.config, None, wall)
            .map_err(|error| native(NativeErrorPayload::plain("Exception", error.to_string())))?;
        let runtime = get_runtime().handle().clone();
        let clock: Arc<dyn WrapperClock> = Arc::new(SystemClock::new());
        let assembled = assemble(AssemblyInput {
            config: parsed,
            client: client.clone(),
            caches,
            scheduler,
            clock: Arc::clone(&clock),
            runtime,
        })
        .map_err(|error| native(NativeErrorPayload::plain("Exception", error.to_string())))?;
        Ok(Self {
            _router: assembled.router,
            completion: assembled.completion,
            generic: assembled.generic,
            _client: client,
            _clock: clock,
            _sleeper: TokioSleeper,
        })
    }

    #[cfg_attr(test, mutants::skip)]
    fn completion(&self, py: Python<'_>, request: &str) -> PyResult<Py<PyAny>> {
        let arguments = object_text(request, REQUEST, OBJECT).map_err(convert_error)?;
        let completion = Arc::clone(&self.completion);
        let outcome =
            py.detach(move || get_runtime().block_on(completion.completion(arguments, None, None)));
        let answer =
            outcome.map_err(|error| native(NativeErrorPayload::from_router_error(&error)))?;
        sync_answer(py, answer)
    }

    #[cfg_attr(test, mutants::skip)]
    fn acompletion<'py>(&self, py: Python<'py>, request: &str) -> PyResult<Bound<'py, PyAny>> {
        let arguments = object_text(request, REQUEST, OBJECT).map_err(convert_error)?;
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
        let arguments = object_text(request, REQUEST, OBJECT).map_err(convert_error)?;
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
        let call = generic_request(request).map_err(convert_error)?;
        let generic = Arc::clone(&self.generic);
        future_into_py(py, async move {
            let outcome = generic
                .generic_call(call)
                .await
                .map_err(|error| native(NativeErrorPayload::from_generic_error(&error)))?;
            Python::attach(|attached| generic_answer(attached, outcome))
        })
    }

    #[pyo3(name = "batch_one_model_multiple_requests")]
    #[cfg_attr(test, mutants::skip)]
    fn batch_multi<'py>(&self, py: Python<'py>, request: &str) -> PyResult<Bound<'py, PyAny>> {
        let arguments = object_text(request, REQUEST, OBJECT).map_err(convert_error)?;
        let completion = Arc::clone(&self.completion);
        future_into_py(py, async move {
            let answers = completion
                .batch_one_model_multiple_requests(&arguments, None, None)
                .await
                .map_err(|error| native(NativeErrorPayload::from_router_error(&error)))?;
            batch_answer(&answers).map_err(convert_error)
        })
    }

    #[cfg_attr(test, mutants::skip)]
    fn batch_fastest_response<'py>(
        &self,
        py: Python<'py>,
        request: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        let arguments = object_text(request, REQUEST, OBJECT).map_err(convert_error)?;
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
fn sync_answer(py: Python<'_>, answer: SyncAnswer) -> PyResult<Py<PyAny>> {
    match answer {
        SyncAnswer::Response(body) => {
            let text = serde_json::to_string(body.as_ref())
                .map_err(|source| convert_error(ConvertError::Encode { source }))?;
            Ok(PyString::new(py, &text).into_any().unbind())
        }
        SyncAnswer::Stream(stream) => {
            Ok(Py::new(py, NativeRouterChatStream::new(ChatSource::Sync(stream)))?.into_any())
        }
    }
}

#[cfg_attr(test, mutants::skip)]
fn async_answer(py: Python<'_>, answer: AsyncAnswer) -> PyResult<Py<PyAny>> {
    match answer {
        AsyncAnswer::Response(body) => {
            let text = serde_json::to_string(body.as_ref())
                .map_err(|source| convert_error(ConvertError::Encode { source }))?;
            Ok(PyString::new(py, &text).into_any().unbind())
        }
        AsyncAnswer::Stream(stream) => {
            Ok(Py::new(py, NativeRouterChatStream::new(ChatSource::Async(stream)))?.into_any())
        }
    }
}

#[cfg_attr(test, mutants::skip)]
fn generic_answer(py: Python<'_>, outcome: GenericOutcome) -> PyResult<Py<PyAny>> {
    match outcome {
        GenericOutcome::Json(body) => {
            let text = serde_json::to_string(&body)
                .map_err(|source| convert_error(ConvertError::Encode { source }))?;
            Ok(PyString::new(py, &text).into_any().unbind())
        }
        GenericOutcome::Stream(stream) => {
            let handle = Py::new(
                py,
                NativeRouterMessagesStream::new(MessagesStream::new(stream)),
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
