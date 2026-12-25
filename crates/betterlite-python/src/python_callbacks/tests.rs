#![cfg(test)]

use std::collections::BTreeMap;
use std::ffi::{CStr, CString};
use std::sync::Arc;

use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::{LoggerEvent, SuccessCall};
use betterlite_logging::callback_logger::resolver::LoggerResolver;
use betterlite_logging::logging_pre_post::hooks::PreCallEvent;
use betterlite_logging::registry::error::RegistryError;
use betterlite_logging::registry::phases::CallbackPhase;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use pyo3::prelude::*;
use pyo3::types::PyDict;
use pyo3_async_runtimes::TaskLocals;
use rstest::rstest;
use tokio_util::task::TaskTracker;

use super::registered::RegisteredCallbacks;
use super::registry::{CallbackLists, SessionCallbacks, build_registry};
use super::target::PythonShared;

// stand-ins for betterlite's CustomLogger and print_verbose, which need the built package, and a loop the coroutines run on
const SETUP: &CStr = c"
import asyncio, threading

seen = []

class CustomLogger:
    def redact_standard_logging_payload_from_model_call_details(self, model_call_details):
        return model_call_details
    def log_input_event(self, model, messages, kwargs, print_verbose, callback_func):
        kwargs['log_event_type'] = 'pre_api_call'
        callback_func(kwargs)
    async def async_log_event(self, kwargs, response_obj, start_time, end_time, print_verbose, callback_func):
        kwargs['log_event_type'] = 'post_api_call'
        await callback_func(kwargs, response_obj, start_time, end_time)
    def log_event(self, kwargs, response_obj, start_time, end_time, print_verbose, callback_func):
        kwargs['log_event_type'] = 'post_api_call'
        callback_func(kwargs, response_obj, start_time, end_time)

class Recorder(CustomLogger):
    def __init__(self, label):
        self.label = label
    def log_pre_api_call(self, model, messages, kwargs):
        seen.append((self.label, 'pre', model))
    async def async_log_success_event(self, kwargs, response_obj, start_time, end_time):
        seen.append((self.label, 'success', kwargs['standard_logging_object']['call_type'], response_obj))
    async def async_log_failure_event(self, kwargs, response_obj, start_time, end_time):
        seen.append((self.label, 'failure', kwargs['standard_logging_object']['call_type'], response_obj))

class Redacting(Recorder):
    def redact_standard_logging_payload_from_model_call_details(self, model_call_details):
        return {**model_call_details, 'standard_logging_object': {'call_type': 'redacted'}}

class Raising(Recorder):
    async def async_log_success_event(self, kwargs, response_obj, start_time, end_time):
        raise RuntimeError('the logger is down')

class AsyncCallable:
    async def __call__(self, kwargs, response_obj, start_time, end_time):
        seen.append(('callable', kwargs['log_event_type']))

def sync_function(kwargs, response_obj=None, start_time=None, end_time=None):
    seen.append(('sync', kwargs['log_event_type']))

async def async_function(kwargs, response_obj, start_time, end_time):
    seen.append(('async', kwargs['log_event_type']))

def print_verbose(text):
    pass

loop = asyncio.new_event_loop()
threading.Thread(target=loop.run_forever, daemon=True).start()
";

const PAYLOAD: &str = r#"{
    "id": "chatcmpl-1",
    "trace_id": "trace-1",
    "session_id": "session-1",
    "call_type": "_arealtime",
    "response_cost": 0.5,
    "status": "success",
    "status_fields": {"llm_api_status": "success", "guardrail_status": "not_run"},
    "total_tokens": 5,
    "prompt_tokens": 2,
    "completion_tokens": 3,
    "startTime": 1704067200.0,
    "endTime": 1704067201.5,
    "completionStartTime": 1704067200.5,
    "response_time": 1.0,
    "model_map_information": {"model_map_key": "", "model_map_value": null},
    "model": "gpt-realtime",
    "api_base": "https://api.openai.com",
    "metadata": {},
    "saved_cache_cost": 0.0,
    "request_tags": [],
    "model_parameters": {},
    "hidden_params": {},
    "messages": [],
    "response": {}
}"#;

struct Native;

impl CallbackLogger for Native {
    fn callback_name(&self) -> &'static str {
        "known"
    }
}

// the catalog answers one name and refuses the rest, as LoggerCatalog does for a name it has no arm for
struct OneName;

impl LoggerResolver for OneName {
    fn resolve(
        &self,
        name: &str,
        _params: &BTreeMap<String, String>,
    ) -> Result<Option<Arc<dyn CallbackLogger>>, RegistryError> {
        if name == "known" {
            return Ok(Some(Arc::new(Native)));
        }
        Err(RegistryError::UnavailableAdapter {
            name: name.to_owned(),
        })
    }
}

fn list(globals: &Bound<'_, PyDict>, name: &str) -> Vec<Py<PyAny>> {
    globals
        .get_item(name)
        .unwrap()
        .map_or_else(Vec::new, |value| value.extract().unwrap())
}

// runs the stand-ins, then the case's assignments to the six lists, and builds the registry from them
fn registered(lists: &str) -> (SessionCallbacks, Py<PyDict>) {
    Python::initialize();
    Python::attach(|py| {
        let globals = PyDict::new(py);
        py.run(SETUP, Some(&globals), None).unwrap();
        py.run(&CString::new(lists).unwrap(), Some(&globals), None)
            .unwrap();
        let item = |name: &str| globals.get_item(name).unwrap().unwrap();
        let registered = RegisteredCallbacks {
            lists: CallbackLists {
                callbacks: list(&globals, "callbacks"),
                input_callback: list(&globals, "input_callback"),
                success_callback: list(&globals, "success_callback"),
                failure_callback: list(&globals, "failure_callback"),
                async_success_callback: list(&globals, "_async_success_callback"),
                async_failure_callback: list(&globals, "_async_failure_callback"),
            },
            custom_logger: item("CustomLogger").unbind(),
            shared: Arc::new(PythonShared {
                function_logger: item("CustomLogger").call0().unwrap().unbind(),
                print_verbose: item("print_verbose").unbind(),
                locals: TaskLocals::new(item("loop")),
                tasks: TaskTracker::new(),
            }),
        };
        let callbacks = build_registry(py, &registered, &OneName).unwrap();
        (callbacks, globals.unbind())
    })
}

fn names(callbacks: &SessionCallbacks, phase: CallbackPhase) -> Vec<String> {
    callbacks
        .registry
        .phase_identities(phase)
        .map(|identity| identity.class_name.clone())
        .collect()
}

#[rstest]
#[case::logger_in_callbacks("callbacks = [Recorder('first')]", &["Recorder"], &["Recorder"], 1)]
#[case::sync_function_in_callbacks(
    "callbacks = [sync_function]",
    &["sync_function"],
    &["sync_function"],
    1
)]
#[case::async_function_in_callbacks(
    "callbacks = [async_function]",
    &["async_function"],
    &["async_function"],
    0
)]
#[case::async_function_in_success("success_callback = [async_function]", &["async_function"], &[], 0)]
#[case::async_callable_in_success("success_callback = [AsyncCallable()]", &["AsyncCallable"], &[], 0)]
#[case::sync_function_in_success("success_callback = [sync_function]", &[], &[], 0)]
#[case::logger_in_success("success_callback = [Recorder('first')]", &[], &[], 0)]
#[case::sync_function_in_failure("failure_callback = [sync_function]", &[], &["sync_function"], 0)]
#[case::logger_in_input("input_callback = [Recorder('first')]", &[], &[], 1)]
#[case::logger_in_async_failure(
    "_async_failure_callback = [Recorder('first')]",
    &[],
    &["Recorder"],
    0
)]
#[case::one_logger_in_two_lists(
    "shared = Recorder('first')\ncallbacks = [shared]\n_async_success_callback = [shared]",
    &["Recorder"],
    &["Recorder"],
    1
)]
#[case::two_loggers_with_one_key(
    "callbacks = [Recorder('first'), Recorder('first'), Recorder('second')]",
    &["Recorder", "Recorder"],
    &["Recorder", "Recorder"],
    3
)]
#[case::one_logger_in_callbacks_and_input(
    "shared = Recorder('first')\ncallbacks = [shared]\ninput_callback = [shared]",
    &["Recorder"],
    &["Recorder"],
    1
)]
#[case::names_resolve_or_skip("callbacks = ['no_such_logger', 'known']", &["known"], &["known"], 0)]
fn registers_each_object_in_the_phases_its_lists_give_it(
    #[case] lists: &str,
    #[case] success: &[&str],
    #[case] failure: &[&str],
    #[case] input: usize,
) {
    let (callbacks, _globals) = registered(lists);
    assert_eq!(names(&callbacks, CallbackPhase::Success), success);
    assert_eq!(names(&callbacks, CallbackPhase::Failure), failure);
    assert_eq!(callbacks.input.len(), input);
}

fn event() -> Arc<LoggerEvent> {
    Arc::new(LoggerEvent {
        payload: Arc::new(serde_json::from_str(PAYLOAD).unwrap()),
        dynamic_params: Arc::new(Json::Object(IndexMap::new())),
        litellm_metadata: Arc::new(IndexMap::new()),
        stream: false,
        guardrail_snapshot: None,
    })
}

// the lifecycle's order: every success logger, then every failure logger, then each frame's input callbacks
async fn dispatch(callbacks: &SessionCallbacks) -> Vec<Result<(), LoggerError>> {
    let event = event();
    let call = Arc::new(SuccessCall {
        call_details: IndexMap::from([(
            String::from("call_type"),
            Json::Text(String::from("_arealtime")),
        )]),
        response: Json::List(vec![Json::Object(IndexMap::new())]),
        message_logging_redacted: false,
        upstream: None,
    });
    let mut outcomes = Vec::new();
    for logger in callbacks.registry.loggers(CallbackPhase::Success) {
        outcomes.push(
            logger
                .async_log_success_call(Arc::clone(&event), Arc::clone(&call))
                .await,
        );
    }
    for logger in callbacks.registry.loggers(CallbackPhase::Failure) {
        outcomes.push(logger.async_log_failure_event(Arc::clone(&event)).await);
    }
    let details = Json::Object(IndexMap::new());
    let pre = PreCallEvent {
        model: "gpt-realtime",
        messages: &Json::List(Vec::new()),
        details: &details,
    };
    for logger in &callbacks.input {
        logger.log_pre_api_call(&pre).unwrap();
    }
    outcomes
}

fn seen(globals: &Py<PyDict>) -> String {
    Python::attach(|py| {
        let recorded = globals.bind(py).get_item("seen").unwrap().unwrap();
        recorded.repr().unwrap().extract().unwrap()
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn each_phase_calls_what_litellm_hands_its_callbacks() {
    let (callbacks, globals) = registered(
        "callbacks = [Recorder('first'), Redacting('second')]\nsuccess_callback = [async_function]\nfailure_callback = [sync_function]",
    );
    let outcomes = dispatch(&callbacks).await;
    assert!(outcomes.iter().all(Result::is_ok), "{outcomes:?}");
    assert_eq!(
        seen(&globals),
        "[('first', 'success', '_arealtime', [{}]), ('second', 'success', 'redacted', [{}]), ('async', 'post_api_call'), ('first', 'failure', '_arealtime', None), ('second', 'failure', '_arealtime', None), ('sync', 'post_api_call'), ('first', 'pre', 'gpt-realtime'), ('second', 'pre', 'gpt-realtime')]"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_raising_callback_leaves_the_next_one_running() {
    let (callbacks, globals) = registered("callbacks = [Raising('down'), Recorder('first')]");
    let outcomes = dispatch(&callbacks).await;
    let failed = outcomes.first().unwrap().as_ref().unwrap_err();
    assert!(
        failed.to_string().contains("the logger is down"),
        "{failed}"
    );
    assert!(outcomes.iter().skip(1).all(Result::is_ok), "{outcomes:?}");
    assert_eq!(
        seen(&globals),
        "[('first', 'success', '_arealtime', [{}]), ('down', 'failure', '_arealtime', None), ('first', 'failure', '_arealtime', None), ('down', 'pre', 'gpt-realtime'), ('first', 'pre', 'gpt-realtime')]"
    );
}
