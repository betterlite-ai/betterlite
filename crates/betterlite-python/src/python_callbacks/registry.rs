use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_logging::callback_logger::resolver::LoggerResolver;
use betterlite_logging::dynamic_callbacks::MAX_CALLBACKS_PER_LIST;
use betterlite_logging::logging_pre_post::hooks::ApiCallLogger;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use indexmap::IndexMap;
use pyo3::intern;
use pyo3::prelude::*;

use super::entry::{self, Entry, Timing};
use super::logger::{Handler, PythonLogger};
use super::registered::RegisteredCallbacks;
use super::target::{Kind, PythonShared, PythonTarget};

// function_setup's six lists, the call's callbacks kwarg already after litellm.callbacks
pub(crate) struct CallbackLists {
    pub(crate) callbacks: Vec<Py<PyAny>>,
    pub(crate) input_callback: Vec<Py<PyAny>>,
    pub(crate) success_callback: Vec<Py<PyAny>>,
    pub(crate) failure_callback: Vec<Py<PyAny>>,
    pub(crate) async_success_callback: Vec<Py<PyAny>>,
    pub(crate) async_failure_callback: Vec<Py<PyAny>>,
}

// The registry the success and failure dispatches read, and the loggers each frame's pre_call runs
pub(crate) struct SessionCallbacks {
    pub(crate) registry: CallbackRegistry,
    pub(crate) input: Vec<Arc<dyn ApiCallLogger>>,
}

#[derive(Clone, Copy)]
enum Source {
    Callbacks,
    Input,
    Success,
    Failure,
    AsyncSuccess,
    AsyncFailure,
}

// One object as function_setup leaves it: in every list its handlers name, once
struct Planned {
    identity: CallbackIdentity,
    callback: Py<PyAny>,
    kind: Kind,
    handlers: BTreeSet<Handler>,
}

struct Plan {
    objects: Vec<Planned>,
    inputs: Vec<Planned>,
    names: Vec<(String, CallbackList)>,
}

// What an async call runs for an object after function_setup copies callbacks into every list and its safety net moves async functions
const fn handlers_for(source: Source, entry: &Entry) -> &'static [Handler] {
    match (source, entry) {
        (Source::Callbacks, Entry::Logger(_)) => {
            &[Handler::Input, Handler::AsyncSuccess, Handler::AsyncFailure]
        }
        (Source::Callbacks, Entry::Function(_, Timing::Sync)) => &[
            Handler::Input,
            Handler::AsyncSuccess,
            Handler::AsyncFailure,
            Handler::SyncFailure,
        ],
        (Source::Callbacks, Entry::Function(_, Timing::Async)) => {
            &[Handler::AsyncSuccess, Handler::AsyncFailure]
        }
        (Source::Input, Entry::Logger(_) | Entry::Function(_, Timing::Sync)) => &[Handler::Input],
        (Source::Success, Entry::Function(_, Timing::Async))
        | (
            Source::AsyncSuccess,
            Entry::Logger(_) | Entry::Function(_, Timing::Sync | Timing::Async),
        ) => &[Handler::AsyncSuccess],
        (Source::Failure, Entry::Function(_, Timing::Sync)) => &[Handler::SyncFailure],
        (Source::Failure, Entry::Function(_, Timing::Async))
        | (
            Source::AsyncFailure,
            Entry::Logger(_) | Entry::Function(_, Timing::Sync | Timing::Async),
        ) => &[Handler::AsyncFailure],
        (Source::Input, Entry::Function(_, Timing::Async))
        | (Source::Success, Entry::Logger(_) | Entry::Function(_, Timing::Sync))
        | (Source::Failure, Entry::Logger(_))
        | (
            Source::Callbacks
            | Source::Input
            | Source::Success
            | Source::Failure
            | Source::AsyncSuccess
            | Source::AsyncFailure,
            Entry::Name(_),
        ) => &[],
    }
}

// the list a resolved integration joins; pre_call's names are LiteLLM's supabase and sentry clients, which no catalog arm builds
const fn name_list(source: Source) -> Option<CallbackList> {
    match source {
        Source::Callbacks => Some(CallbackList::Callbacks),
        Source::Success | Source::AsyncSuccess => Some(CallbackList::Success),
        Source::Failure | Source::AsyncFailure => Some(CallbackList::Failure),
        Source::Input => None,
    }
}

impl Plan {
    fn add(&mut self, py: Python<'_>, source: Source, entry: Entry) -> PyResult<()> {
        let handlers = handlers_for(source, &entry);
        let (callback, kind) = match entry {
            Entry::Name(name) => {
                if let Some(list) = name_list(source) {
                    self.names.push((name, list));
                }
                return Ok(());
            }
            Entry::Logger(logger) => (logger, Kind::Logger),
            Entry::Function(function, _timing) => (function, Kind::Function),
        };
        if handlers.is_empty() {
            return Ok(());
        }
        let identity = entry::identity(callback.bind(py), kind)?;
        if handlers.contains(&Handler::Input) {
            self.add_input(py, &callback, &identity, kind);
        }
        self.add_logged(Planned {
            identity,
            callback,
            kind,
            handlers: handlers
                .iter()
                .copied()
                .filter(|handler| *handler != Handler::Input)
                .collect(),
        });
        Ok(())
    }

    // function_setup's `callback not in litellm.input_callback` compares objects, so two loggers with one key both run pre_call
    fn add_input(
        &mut self,
        py: Python<'_>,
        callback: &Py<PyAny>,
        identity: &CallbackIdentity,
        kind: Kind,
    ) {
        if self
            .inputs
            .iter()
            .any(|planned| planned.callback.is(callback))
        {
            return;
        }
        self.inputs.push(Planned {
            identity: identity.clone(),
            callback: callback.clone_ref(py),
            kind,
            handlers: BTreeSet::from([Handler::Input]),
        });
    }

    // the success and failure lists add through _safe_add_callback_to_list, which skips a logger whose _get_custom_logger_key is there
    fn add_logged(&mut self, logged: Planned) {
        if logged.handlers.is_empty() {
            return;
        }
        let key = logged.identity.key();
        match self
            .objects
            .iter_mut()
            .find(|planned| planned.identity.key() == key)
        {
            Some(planned) => planned.handlers.extend(logged.handlers),
            None => self.objects.push(logged),
        }
    }
}

// function_setup's order: the async lists as they stand, the callbacks entries it appends, then its pass over the sync lists
fn plan(py: Python<'_>, registered: &RegisteredCallbacks) -> PyResult<Plan> {
    let lists = &registered.lists;
    let ordered = [
        (Source::AsyncSuccess, &lists.async_success_callback),
        (Source::AsyncFailure, &lists.async_failure_callback),
        (Source::Callbacks, &lists.callbacks),
        (Source::Input, &lists.input_callback),
        (Source::Success, &lists.success_callback),
        (Source::Failure, &lists.failure_callback),
    ];
    let mut plan = Plan {
        objects: Vec::new(),
        inputs: Vec::new(),
        names: Vec::new(),
    };
    let custom_logger = registered.custom_logger.bind(py);
    for (source, callbacks) in ordered {
        for callback in callbacks {
            if let Some(entry) = entry::classify(callback.bind(py), custom_logger)? {
                plan.add(py, source, entry)?;
            }
        }
    }
    Ok(plan)
}

impl SessionCallbacks {
    fn add_object(&mut self, planned: Planned, shared: &Arc<PythonShared>) {
        let mut lists = Vec::new();
        if planned.handlers.contains(&Handler::AsyncSuccess) {
            lists.push(CallbackList::Success);
        }
        if planned.handlers.contains(&Handler::AsyncFailure)
            || planned.handlers.contains(&Handler::SyncFailure)
        {
            lists.push(CallbackList::Failure);
        }
        let input = planned.handlers.contains(&Handler::Input);
        let logger = Arc::new(PythonLogger {
            name: planned.identity.class_name.clone(),
            handlers: planned.handlers,
            target: Arc::new(PythonTarget {
                callback: planned.callback,
                kind: planned.kind,
                shared: Arc::clone(shared),
            }),
        });
        for list in lists {
            // a full list is skipped with the registry's own warning, as LiteLLM's MAX_CALLBACKS check skips it
            let _registration = self.registry.register(
                planned.identity.clone(),
                CallbackSink::Logger(Arc::<PythonLogger>::clone(&logger)),
                list,
            );
        }
        if input {
            self.input.push(logger);
        }
    }

    // _init_custom_logger_compatible_class answers None for a name it cannot build, and function_setup skips the name
    fn add_name(
        &mut self,
        py: Python<'_>,
        resolver: &dyn LoggerResolver,
        name: String,
        list: CallbackList,
    ) -> PyResult<()> {
        match resolver.resolve(&name, &BTreeMap::new()) {
            Ok(Some(logger)) => {
                let identity = CallbackIdentity {
                    class_name: name,
                    attributes: IndexMap::new(),
                };
                let _registration =
                    self.registry
                        .register(identity, CallbackSink::Logger(logger), list);
            }
            Ok(None) => {}
            Err(error) => {
                py.import(intern!(py, "logging"))?
                    .call_method1(intern!(py, "getLogger"), ("LiteLLM",))?
                    .call_method1(
                        intern!(py, "warning"),
                        ("Callback %s is skipped: %s", name, error.to_string()),
                    )?;
            }
        }
        Ok(())
    }
}

// function_setup's lists as the registry's phases: one logger per object, and each name through the catalog
pub(crate) fn build_registry(
    py: Python<'_>,
    registered: &RegisteredCallbacks,
    resolver: &dyn LoggerResolver,
) -> PyResult<SessionCallbacks> {
    let planned = plan(py, registered)?;
    let mut callbacks = SessionCallbacks {
        registry: CallbackRegistry::new(MAX_CALLBACKS_PER_LIST),
        input: Vec::new(),
    };
    for object in planned.objects.into_iter().chain(planned.inputs) {
        callbacks.add_object(object, &registered.shared);
    }
    for (name, list) in planned.names {
        callbacks.add_name(py, resolver, name, list)?;
    }
    Ok(callbacks)
}
