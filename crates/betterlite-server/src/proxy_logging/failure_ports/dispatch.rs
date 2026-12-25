use std::sync::{Arc, Mutex, PoisonError};

use betterlite_logging::dynamic_callbacks::DynamicCallbackLists;
use betterlite_logging::exporter_options::redaction::ResponseStamp;
use betterlite_logging::logging_failure::callbacks::FailureCallbacks;
use betterlite_logging::logging_failure::deployment::DeploymentFailureListener;
use betterlite_logging::logging_failure::handlers;
use betterlite_logging::logging_failure::{
    FailureCall, FailureClock as _, FailureDeps, FailureRecord, FailureReport,
};
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::CorrelationContext;
use betterlite_logging::reservation_binding::stamp_callback_bound;
use tokio::runtime::Handle;
use uuid::Uuid;

use super::runtime::FailureRuntime;

pub type FailureListeners = Arc<Vec<Arc<dyn DeploymentFailureListener>>>;

// which of Logging's failure entries a blocking thread runs on the request's state
#[derive(Clone, Copy)]
pub enum FailureEntry {
    // async_failure_handler alone, as the proxy-only log calls it
    Async,
    // the wrapper's except branch: the reservation leaves the callbacks, then failure_handler and async_failure_handler in that order
    Wrapper,
}

// the request's state and what its failure handlers run over
pub struct StateRun {
    pub runtime: Arc<FailureRuntime>,
    // Router.deployment_callback_on_failure; a proxy-only failure names no deployment, so it has none
    pub listeners: FailureListeners,
    pub state: Arc<Mutex<LoggingState>>,
}

// the response stamp is minted per dispatch, as LiteLLM builds one per redacted payload
pub(crate) fn failure_deps<'deps>(
    runtime: &'deps FailureRuntime,
    listeners: &'deps [Arc<dyn DeploymentFailureListener>],
) -> FailureDeps<'deps> {
    FailureDeps {
        redactor: runtime.redactor.as_ref(),
        payloads: &runtime.payloads,
        clock: &runtime.clock,
        executor: &runtime.executor,
        baseline: runtime.baseline.as_deref(),
        flush: None,
        special_listeners: &[],
        deployment_listeners: listeners,
        counters: Vec::new(),
        excluded_fields: &runtime.excluded_fields,
        stamp: ResponseStamp {
            id: format!("chatcmpl-{}", Uuid::new_v4()),
            created: runtime.clock.now().timestamp(),
        },
        privacy: runtime.privacy,
    }
}

// Logging.failure_handler and async_failure_handler share this frame: the request's dynamic lists and the one registry
pub fn run_failure(
    runtime: &FailureRuntime,
    listeners: &[Arc<dyn DeploymentFailureListener>],
    state: &mut LoggingState,
    report: &FailureReport,
    handle: Option<&Handle>,
) {
    let dynamic = DynamicCallbackLists::from(&state.dynamic_callbacks);
    let callbacks = FailureCallbacks {
        registry: runtime.registry.as_ref(),
        dynamic: Some(&dynamic),
    };
    let deps = failure_deps(runtime, listeners);
    let mut record = FailureRecord::default();
    let mut context = CorrelationContext::default();
    let mut call = FailureCall {
        state,
        record: &mut record,
        context: &mut context,
    };
    match handle {
        Some(runtime_handle) => runtime_handle.block_on(handlers::async_failure_handler(
            &mut call, report, &callbacks, &deps,
        )),
        None => handlers::failure_handler(&mut call, report, &callbacks, &deps),
    }
}

// the dispatch awaits while it holds the request's std lock, so a blocking thread holds it and drives the handlers
pub async fn dispatch_on_state(run: StateRun, report: FailureReport, entry: FailureEntry) {
    let handle = match Handle::try_current() {
        Ok(current) => current,
        Err(missing) => {
            tracing::error!(error = %missing, "the async failure handlers need a running tokio runtime");
            return;
        }
    };
    let tasks = run.runtime.executor.tasks.clone();
    let dispatched = tasks.spawn_blocking(move || {
        let mut locked = run.state.lock().unwrap_or_else(PoisonError::into_inner);
        if matches!(entry, FailureEntry::Wrapper) {
            stamp_callback_bound(&mut locked.litellm_params, false);
            run_failure(&run.runtime, &run.listeners, &mut locked, &report, None);
        }
        run_failure(
            &run.runtime,
            &run.listeners,
            &mut locked,
            &report,
            Some(&handle),
        );
    });
    if let Err(stopped) = dispatched.await {
        tracing::error!(error = %stopped, "the async failure handlers stopped before they finished");
    }
}
