use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use betterlite_config::loader::startup::process_environment;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use betterlite_sdk::completion_call::ports::Sleeper;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};
use betterlite_sdk::router_completion::ports::FallbackRuns;
use betterlite_sdk::router_completion::types::{AsyncAnswer, RouterError, SyncAnswer, SyncBridge};
use betterlite_sdk::router_completion::{RouterCompletion, RouterCompletionParts, RouterSettings};
use betterlite_sdk::router_generic::messages_stream::MessagesStream;
use betterlite_sdk::router_generic::ports::GenericFallbacks;
use betterlite_sdk::router_generic::{RouterGeneric, RouterGenericParts};
use betterlite_sdk::silent_experiment::SilentExperiments;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyString};
use pyo3_async_runtimes::tokio::{future_into_py, get_runtime};

use crate::completion::RagCompletion;
use crate::completion::ports::{SystemClock, TokioSleeper};
use crate::completion::setup::outbound_client;

use super::convert::{
    ConvertError, NativeErrorPayload, VALUE_ERROR, encode, object_field, request_map, text_field,
};
use super::error::{convert_error, generic_error, plain, router_error, runtime_error};
use super::executors::generic_executors;
use super::fallbacks::FallbackEngine;
use super::messages::{RouterEntry, RouterMessages};
use super::services::deployment::DeploymentUpdate;
use super::services::routing::RouterRouting;
use super::services::streams::{BufferedStreams, RouterStreamHelpers};
use super::services::stubs::{
    DeploymentProvider, DeploymentReasoning, DeploymentStamps, DirectScheduler, NoCompaction,
    NoFallbackControls, NoMetrics, NoPrompts, NoRefusalChecks, PassThroughEndpoints,
};
use super::services::target::RouterTarget;
use super::settings;
use super::streams::{NativeRouterChatStream, NativeRouterMessagesStream};

// The session text a router's completion target is built with: no Python-session settings beyond the defaults.
const TARGET_SETTINGS: &str = "{}";
const TARGET_SESSION: &str = "{}";
// A batch item that answers with a stream cannot be written into the JSON list the batch returns.
const BATCH_STREAM: &str = "a batch item cannot answer with a stream";
const UNSUPPORTED_PASSTHROUGH: &str =
    "the call type answered an HTTP passthrough reply the router bridge cannot carry";
const BRIDGE_PANICKED: &str = "the synchronous fallback call panicked";

// The sync fallback wrapper blocks on its own thread, since the runtime is already driving this one.
struct ThreadedBridge {
    runtime: tokio::runtime::Handle,
}

impl SyncBridge for ThreadedBridge {
    fn block_on(
        &self,
        future: Pin<Box<dyn Future<Output = Result<SyncAnswer, RouterError>> + Send + '_>>,
    ) -> Result<SyncAnswer, RouterError> {
        let runtime = self.runtime.clone();
        std::thread::scope(|scope| {
            let call = scope.spawn(move || runtime.block_on(future));
            call.join()
                .map_err(|_panic| RouterError::from(BRIDGE_PANICKED))?
        })
    }
}

// One Python Router: B6020's RouterCompletion and B6021's RouterGeneric over this instance's client and clock.
#[pyclass(module = "betterlite._native")]
pub(crate) struct NativeRouter {
    completion: Arc<RouterCompletion>,
    generic: Arc<RouterGeneric>,
}

#[pymethods]
impl NativeRouter {
    #[new]
    #[cfg_attr(test, mutants::skip)]
    fn new(settings_json: &str) -> PyResult<Self> {
        let config = settings::parse(settings_json).map_err(convert_error)?;
        let environment = process_environment();
        let client = outbound_client(&environment).map_err(|error| runtime_error(&error))?;
        let routing = Arc::new(RouterRouting::new(config.deployments, config.cooldown_time));
        let sleeper: Arc<dyn Sleeper> = Arc::new(TokioSleeper);
        let fallbacks = Arc::new(FallbackEngine::new(
            Arc::clone(&routing),
            sleeper,
            config.num_retries,
            config.retry_policy,
        ));
        let router_settings = Arc::new(config.settings);
        let completion = build_completion(
            Arc::clone(&routing),
            Arc::clone(&fallbacks),
            Arc::clone(&router_settings),
        )?;
        let messages = Arc::new(RouterMessages::build().map_err(|error| runtime_error(&error))?);
        let generic = build_generic(&completion, fallbacks, router_settings, &client, messages)?;
        Ok(Self {
            completion,
            generic,
        })
    }

    // Router.completion's blocking form: one sync call on the runtime, this thread's GIL released.
    #[cfg_attr(test, mutants::skip)]
    fn completion(&self, py: Python<'_>, request: &str) -> PyResult<Py<PyAny>> {
        let request = request_map(request).map_err(convert_error)?;
        let completion = Arc::clone(&self.completion);
        let outcome = py.detach(move || get_runtime().block_on(completion.completion(request)));
        let answer = outcome.map_err(router_error)?;
        sync_answer(py, answer)
    }

    #[cfg_attr(test, mutants::skip)]
    fn acompletion<'py>(&self, py: Python<'py>, request: &str) -> PyResult<Bound<'py, PyAny>> {
        let request = request_map(request).map_err(convert_error)?;
        let completion = Arc::clone(&self.completion);
        future_into_py(py, async move {
            let answer = completion
                .acompletion(request)
                .await
                .map_err(router_error)?;
            Python::attach(|attached| async_answer(attached, answer))
        })
    }

    // Router.anthropic_messages: B6021's mid-stream fallback entry, over B982's host.
    #[cfg_attr(test, mutants::skip)]
    fn anthropic_messages<'py>(
        &self,
        py: Python<'py>,
        request: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        let request = request_map(request).map_err(convert_error)?;
        let generic = Arc::clone(&self.generic);
        future_into_py(py, async move {
            let outcome = generic
                .anthropic_messages(request)
                .await
                .map_err(generic_error)?;
            Python::attach(|attached| generic_answer(attached, outcome))
        })
    }

    // Router's generic call types: anthropic_messages or a registered executor, by the request's call_type.
    #[cfg_attr(test, mutants::skip)]
    fn generic_call<'py>(&self, py: Python<'py>, request: &str) -> PyResult<Bound<'py, PyAny>> {
        let call = generic_request(request).map_err(convert_error)?;
        let generic = Arc::clone(&self.generic);
        future_into_py(py, async move {
            let outcome = generic.generic_call(call).await.map_err(generic_error)?;
            Python::attach(|attached| generic_answer(attached, outcome))
        })
    }

    // Router.abatch_completion_one_model_multiple_requests: one answer per message list, in order.
    #[cfg_attr(test, mutants::skip)]
    fn batch_one_model_multiple_requests<'py>(
        &self,
        py: Python<'py>,
        request: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        let request = request_map(request).map_err(convert_error)?;
        let completion = Arc::clone(&self.completion);
        future_into_py(py, async move {
            let answers = completion
                .batch_one_model_multiple_requests(&request)
                .await
                .map_err(router_error)?;
            batch_answer(&answers)
        })
    }

    // Router.abatch_completion_fastest_response: the first model group to answer, as one answer.
    #[cfg_attr(test, mutants::skip)]
    fn batch_fastest_response<'py>(
        &self,
        py: Python<'py>,
        request: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        let request = request_map(request).map_err(convert_error)?;
        let completion = Arc::clone(&self.completion);
        future_into_py(py, async move {
            let answer = completion
                .batch_fastest_response(&request)
                .await
                .map_err(router_error)?;
            Python::attach(|attached| async_answer(attached, answer))
        })
    }
}

#[cfg_attr(test, mutants::skip)]
fn build_completion(
    routing: Arc<RouterRouting>,
    fallbacks: Arc<FallbackEngine>,
    router_settings: Arc<RouterSettings>,
) -> PyResult<Arc<RouterCompletion>> {
    let completion = RagCompletion::build(TARGET_SETTINGS, TARGET_SESSION)
        .map_err(|error| runtime_error(&error))?;
    let target = Arc::new(RouterTarget::new(completion));
    let runs: Arc<dyn FallbackRuns> = Arc::clone(&fallbacks);
    let parts = completion_parts(routing, runs, Arc::clone(&router_settings), target);
    Ok(Arc::new(RouterCompletion {
        parts: Arc::new(parts),
        settings: router_settings,
        counters: Arc::new(Mutex::new(BTreeMap::new())),
    }))
}

fn completion_parts(
    routing: Arc<RouterRouting>,
    fallbacks: Arc<dyn FallbackRuns>,
    router_settings: Arc<RouterSettings>,
    target: Arc<RouterTarget>,
) -> RouterCompletionParts {
    RouterCompletionParts {
        routing,
        stamps: Arc::new(DeploymentStamps),
        fallbacks,
        helpers: Arc::new(RouterStreamHelpers),
        streams: Arc::new(BufferedStreams),
        reasoning: Arc::new(DeploymentReasoning),
        compaction: Arc::new(NoCompaction),
        scheduler: Arc::new(DirectScheduler),
        metrics: Arc::new(NoMetrics),
        clients: Arc::new(DeploymentUpdate::new(router_settings)),
        prompts: Arc::new(NoPrompts),
        silent: SilentExperiments {
            runtime: get_runtime(),
        },
        clock: Arc::new(SystemClock::new()),
        bridge: Arc::new(ThreadedBridge {
            runtime: get_runtime(),
        }),
        async_target: Arc::clone(&target),
        sync_target: target,
    }
}

#[cfg_attr(test, mutants::skip)]
fn build_generic(
    completion: &Arc<RouterCompletion>,
    fallbacks: Arc<FallbackEngine>,
    router_settings: Arc<RouterSettings>,
    client: &ProxiedClient,
    messages: Arc<RouterMessages>,
) -> PyResult<Arc<RouterGeneric>> {
    let runs: Arc<dyn GenericFallbacks> = fallbacks;
    let parts = RouterGenericParts {
        completion: RouterCompletion::clone(completion),
        fallbacks: runs,
        deployments: Arc::new(DeploymentUpdate::new(router_settings)),
        providers: Arc::new(DeploymentProvider),
        endpoints: Arc::new(PassThroughEndpoints),
        controls: Arc::new(NoFallbackControls),
        refusal: Arc::new(NoRefusalChecks),
        messages,
        entry: Arc::new(RouterEntry),
    };
    let generic = RouterGeneric::new(parts, generic_executors(client))
        .map_err(|error| runtime_error(&error))?;
    Ok(Arc::new(generic))
}

// {"call_type": "...", "args": {...}}: the two fields GenericRequest carries.
fn generic_request(text: &str) -> Result<GenericRequest, ConvertError> {
    let fields = request_map(text)?;
    let call_type = text_field(&fields, "call_type")?.ok_or(ConvertError::Field {
        field: "call_type",
        expected: "a string",
    })?;
    let args = object_field(&fields, "args")?.unwrap_or_default();
    Ok(GenericRequest { call_type, args })
}

fn sync_answer(py: Python<'_>, answer: SyncAnswer) -> PyResult<Py<PyAny>> {
    match answer {
        SyncAnswer::Response(body) => text_object(py, &body),
        SyncAnswer::Stream(stream) => {
            Ok(Py::new(py, NativeRouterChatStream::sync_stream(stream))?.into_any())
        }
    }
}

fn async_answer(py: Python<'_>, answer: AsyncAnswer) -> PyResult<Py<PyAny>> {
    match answer {
        AsyncAnswer::Response(body) => text_object(py, &body),
        AsyncAnswer::Stream(stream) => {
            Ok(Py::new(py, NativeRouterChatStream::async_stream(stream))?.into_any())
        }
    }
}

fn generic_answer(py: Python<'_>, outcome: GenericOutcome) -> PyResult<Py<PyAny>> {
    match outcome {
        GenericOutcome::Json(body) => text_object(py, &body),
        GenericOutcome::Stream(stream) => {
            let handle = Py::new(
                py,
                NativeRouterMessagesStream::new(MessagesStream::new(stream)),
            )?;
            Ok(handle.into_any())
        }
        GenericOutcome::Bytes(bytes) => Ok(PyBytes::new(py, &bytes).into_any().unbind()),
        GenericOutcome::Http(_reply) => {
            Err(plain(VALUE_ERROR, String::from(UNSUPPORTED_PASSTHROUGH)))
        }
    }
}

fn text_object(py: Python<'_>, body: &Json) -> PyResult<Py<PyAny>> {
    let text = encode(body).map_err(convert_error)?;
    Ok(PyString::new(py, &text).into_any().unbind())
}

// The batch's JSON list: responses as their bodies, failures as their payload object with "error" set.
fn batch_answer(answers: &[Result<AsyncAnswer, RouterError>]) -> PyResult<String> {
    let mut items = Vec::with_capacity(answers.len());
    for answer in answers {
        match answer {
            Ok(AsyncAnswer::Response(body)) => items.push(body.as_ref().clone()),
            Ok(AsyncAnswer::Stream(_stream)) => {
                let payload = NativeErrorPayload::plain(VALUE_ERROR, String::from(BATCH_STREAM));
                items.push(payload.error_item().map_err(convert_error)?);
            }
            Err(error) => {
                let item = NativeErrorPayload::from_router_error(error)
                    .error_item()
                    .map_err(convert_error)?;
                items.push(item);
            }
        }
    }
    encode(&Json::List(items)).map_err(convert_error)
}
