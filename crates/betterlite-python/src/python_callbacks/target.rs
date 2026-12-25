use std::sync::Arc;

use betterlite_logging::callback_logger::event::{LoggerEvent, SuccessCall};
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_logging::logging_pre_post::hooks::{PostCallEvent, PreCallEvent};
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use pyo3::exceptions::PyValueError;
use pyo3::intern;
use pyo3::prelude::*;
use pyo3::types::PyDict;
use pyo3_async_runtimes::TaskLocals;
use rust_decimal::Decimal;
use serde::Serialize;
use tokio_util::task::TaskTracker;

// What every Python callback of one call shares: the CustomLogger() LiteLLM calls functions through, its print_verbose, the caller's loop and the blocking pool
pub(crate) struct PythonShared {
    pub(crate) function_logger: Py<PyAny>,
    pub(crate) print_verbose: Py<PyAny>,
    pub(crate) locals: TaskLocals,
    pub(crate) tasks: TaskTracker,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Logger,
    Function,
}

// One registered object and the shapes LiteLLM's handlers call it with
pub(crate) struct PythonTarget {
    pub(crate) callback: Py<PyAny>,
    pub(crate) kind: Kind,
    pub(crate) shared: Arc<PythonShared>,
}

// A logger's own method, and the CustomLogger() method a function goes through
#[derive(Clone, Copy)]
struct Methods {
    logger: &'static str,
    function: &'static str,
}

const SUCCESS: Methods = Methods {
    logger: "async_log_success_event",
    function: "async_log_event",
};
const ASYNC_FAILURE: Methods = Methods {
    logger: "async_log_failure_event",
    function: "async_log_event",
};
const SYNC_FAILURE: Methods = Methods {
    logger: "log_failure_event",
    function: "log_event",
};
const PRE_CALL: Methods = Methods {
    logger: "log_pre_api_call",
    function: "log_input_event",
};

// the failure dispatch hands a logger only the event, so kwargs is its payload and its metadata (B251)
#[derive(Serialize)]
struct FailureKwargs<'event> {
    standard_logging_object: &'event StandardLoggingPayload,
    litellm_metadata: &'event IndexMap<String, Json>,
}

// What one dispatch hands a callback: the call's details on success, only the event on failure, whose sync and async handlers call different methods
#[derive(Clone, Copy)]
pub(crate) enum Outcome<'call> {
    Success(&'call SuccessCall),
    AsyncFailure,
    SyncFailure,
}

impl PythonTarget {
    // the session's messages are the success response_obj, since _success_handler_helper_fn keeps a list result unnormalized; a failure's is None
    pub(crate) fn logged<'py>(
        &self,
        py: Python<'py>,
        event: &LoggerEvent,
        outcome: Outcome<'_>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let methods = match outcome {
            Outcome::Success(_) => SUCCESS,
            Outcome::AsyncFailure => ASYNC_FAILURE,
            Outcome::SyncFailure => SYNC_FAILURE,
        };
        let (kwargs, response) = match outcome {
            Outcome::Success(call) => {
                let details = json_value(py, &call.call_details)?;
                details.set_item(
                    intern!(py, "standard_logging_object"),
                    json_value(py, event.payload.as_ref())?,
                )?;
                let kwargs = match self.kind {
                    Kind::Logger => redacted(self.callback.bind(py), details)?,
                    Kind::Function => details,
                };
                (kwargs, json_value(py, &call.response)?)
            }
            Outcome::AsyncFailure | Outcome::SyncFailure => {
                let failed = FailureKwargs {
                    standard_logging_object: event.payload.as_ref(),
                    litellm_metadata: event.litellm_metadata.as_ref(),
                };
                (json_value(py, &failed)?, py.None().into_bound(py))
            }
        };
        let keywords = event_keywords(py, kwargs, response, event.payload.as_ref())?;
        self.call(py, methods, &keywords)
    }

    pub(crate) fn pre_call(&self, py: Python<'_>, event: &PreCallEvent<'_>) -> PyResult<()> {
        let keywords = PyDict::new(py);
        keywords.set_item(intern!(py, "model"), event.model)?;
        keywords.set_item(intern!(py, "messages"), json_value(py, event.messages)?)?;
        keywords.set_item(intern!(py, "kwargs"), json_value(py, event.details)?)?;
        self.call(py, PRE_CALL, &keywords).map(|_answer| ())
    }

    // post_call reaches only a CustomLogger; a function's input event has no post phase
    pub(crate) fn post_call(&self, py: Python<'_>, event: &PostCallEvent<'_>) -> PyResult<()> {
        if self.kind == Kind::Function {
            return Ok(());
        }
        let started = Decimal::try_new(event.start_time.timestamp_micros(), 6_u32)
            .map_err(|error| PyValueError::new_err(error.to_string()))?;
        let keywords = PyDict::new(py);
        keywords.set_item(intern!(py, "kwargs"), json_value(py, event.details)?)?;
        keywords.set_item(intern!(py, "response_obj"), py.None())?;
        keywords.set_item(intern!(py, "start_time"), datetime_value(py, started)?)?;
        keywords.set_item(intern!(py, "end_time"), py.None())?;
        self.callback
            .bind(py)
            .call_method(intern!(py, "log_post_api_call"), (), Some(&keywords))
            .map(|_answer| ())
    }

    // a function goes through CustomLogger's method with print_verbose and itself as callback_func, as LiteLLM's handlers pass them
    fn call<'py>(
        &self,
        py: Python<'py>,
        methods: Methods,
        keywords: &Bound<'py, PyDict>,
    ) -> PyResult<Bound<'py, PyAny>> {
        match self.kind {
            Kind::Logger => self
                .callback
                .bind(py)
                .call_method(methods.logger, (), Some(keywords)),
            Kind::Function => {
                keywords.set_item(
                    intern!(py, "print_verbose"),
                    self.shared.print_verbose.bind(py),
                )?;
                keywords.set_item(intern!(py, "callback_func"), self.callback.bind(py))?;
                self.shared.function_logger.bind(py).call_method(
                    methods.function,
                    (),
                    Some(keywords),
                )
            }
        }
    }
}

// the four keywords every success and failure method takes, with the payload's times as datetimes
fn event_keywords<'py>(
    py: Python<'py>,
    kwargs: Bound<'py, PyAny>,
    response: Bound<'py, PyAny>,
    payload: &StandardLoggingPayload,
) -> PyResult<Bound<'py, PyDict>> {
    let keywords = PyDict::new(py);
    keywords.set_item(intern!(py, "kwargs"), kwargs)?;
    keywords.set_item(intern!(py, "response_obj"), response)?;
    keywords.set_item(
        intern!(py, "start_time"),
        datetime_value(py, payload.start_time)?,
    )?;
    keywords.set_item(
        intern!(py, "end_time"),
        datetime_value(py, payload.end_time)?,
    )?;
    Ok(keywords)
}

// LiteLLM's handlers take datetime.datetime.now() values, naive local times
fn datetime_value(py: Python<'_>, seconds: Decimal) -> PyResult<Bound<'_, PyAny>> {
    let timestamp =
        f64::try_from(seconds).map_err(|error| PyValueError::new_err(error.to_string()))?;
    py.import(intern!(py, "datetime"))?
        .getattr(intern!(py, "datetime"))?
        .call_method1(intern!(py, "fromtimestamp"), (timestamp,))
}

fn json_value<'py, T>(py: Python<'py>, value: &T) -> PyResult<Bound<'py, PyAny>>
where
    T: Serialize,
{
    let text =
        serde_json::to_string(value).map_err(|error| PyValueError::new_err(error.to_string()))?;
    py.import(intern!(py, "json"))?
        .call_method1(intern!(py, "loads"), (text,))
}

// async_success_handler hands a logger model_call_details after its redaction hook, a function the details as they are
fn redacted<'py>(
    logger: &Bound<'py, PyAny>,
    details: Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = logger.py();
    let redaction = PyDict::new(py);
    redaction.set_item(intern!(py, "model_call_details"), details)?;
    logger.call_method(
        intern!(
            py,
            "redact_standard_logging_payload_from_model_call_details"
        ),
        (),
        Some(&redaction),
    )
}
