use std::mem;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use betterlite_core::api::messages_native_stream::{StreamFailureCall, StreamFailureLogging};
use betterlite_core::api::messages_stream_logging::seams::ReportedFailure;
use betterlite_core::api::messages_stream_logging::slots::{HookFailure, PostCallFailureHook};
use betterlite_logging::dynamic_callbacks::DynamicCallbackLists;
use betterlite_logging::exporter_options::redaction::ResponseStamp;
use betterlite_logging::logging_failure::callbacks::FailureCallbacks;
use betterlite_logging::logging_failure::handlers::dispatch_failure_handlers;
use betterlite_logging::logging_failure::{
    FailureCall, FailureClock as _, FailureDeps, FailureRecord, FailureReport,
};
use betterlite_logging::logging_metadata::exception::failure_facts;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::CorrelationContext;
use betterlite_logging::passthrough_stream_lifecycle::failure::{
    StreamFailure, StreamFailureDispatch,
};
use betterlite_logging::passthrough_stream_lifecycle::failure_scheduling::{
    FailureSchedulingCall, schedule_failure_logging,
};
use betterlite_logging::passthrough_stream_lifecycle::lifecycle::StreamLifecycle;
use betterlite_logging::passthrough_stream_lifecycle::partial_usage::AnthropicPartialUsage;
use betterlite_logging::passthrough_stream_lifecycle::ports::StreamWork;
use betterlite_logging::passthrough_stream_logging::object::{
    StreamLoggingObject, StreamLoggingState,
};
use betterlite_logging::passthrough_stream_logging::router::StreamLoggingRouter;
use betterlite_models::decisions::Json;
use tokio::runtime::Handle;
use tokio::sync::OnceCell;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use super::{GatewayStreamSeams, logging_object, logging_state};
use crate::app::inference::failure_logging::FailureExit;
use crate::proxy_logging::failure_ports::runtime::FailureRuntime;

#[derive(Default)]
pub(in super::super) struct Pending {
    pub(in super::super) status: Arc<OnceCell<u16>>,
    jobs: TaskTracker,
}

#[async_trait]
impl PostCallFailureHook for GatewayStreamSeams {
    async fn post_call_failure(&self, error: &ReportedFailure) -> Result<(), HookFailure> {
        // The scheduled callbacks can need the reactor. Wait asynchronously for this
        // stream's worker to release the request lock, even if its queue dropped the job.
        self.failure.jobs.close();
        self.failure.jobs.wait().await;
        let hook = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .parked
            .on_detached_failure
            .take();
        if let Some(armed) = hook {
            let facts = failure_facts(
                &error.kind,
                error.message.clone(),
                self.failure.status.get().copied(),
            );
            armed.fire(Arc::clone(&self.state), &facts).await;
        }
        Ok(())
    }
}

pub(in super::super) struct StreamFailureLog {
    pub(super) seams: Arc<GatewayStreamSeams>,
    pub(super) exit: Arc<FailureExit>,
    pub(super) superseded: Arc<AtomicBool>,
}

#[async_trait]
impl StreamFailureLogging for StreamFailureLog {
    async fn schedule_failure_logging(&self, call: StreamFailureCall) {
        if self.superseded.load(Ordering::Acquire) {
            return;
        }
        let runtime = &self.seams.runtime;
        let failure = StreamFailure::upstream(
            call.failure.kind.clone(),
            call.failure.message.clone(),
            String::new(),
            Arc::new(call.failure),
        );
        let lifecycle = self.lifecycle();
        let body = Json::Object(call.request_body);
        schedule_failure_logging(FailureSchedulingCall {
            lifecycle: &lifecycle,
            logging_obj: logging_object(runtime, Arc::clone(&self.seams.assembled)),
            endpoint_type: call.endpoint,
            request_body: &body,
            raw_bytes: &call.raw_bytes,
            failure: &failure,
            stream_context: None,
        })
        .await;
    }
}

impl StreamFailureLog {
    fn lifecycle(&self) -> StreamLifecycle {
        let runtime = &self.seams.runtime;
        let handles = &runtime.streaming;
        let dispatch = NativeDispatch {
            seams: Arc::clone(&self.seams),
            runtime: Arc::clone(&self.exit.runtime),
        };
        StreamLifecycle {
            tasks: runtime.tasks.clone(),
            router: Arc::clone(&handles.router),
            passthrough: Arc::clone(&runtime.passthrough),
            route: Arc::<StreamLoggingRouter>::clone(&handles.router),
            cost_injection: Arc::clone(&handles.cost_injection),
            anthropic_partial_usage: Arc::<GatewayStreamSeams>::clone(&self.seams),
            failure_dispatch: Arc::new(dispatch),
            queue: Arc::clone(&handles.queue),
            binder: runtime.binder(None),
            deferred: None,
            clock: Arc::clone(&runtime.clock),
            cost_injection_enabled: false,
        }
    }
}

// B3609 runs this on a blocking worker. Keep the request locked only for the synchronous usage recovery.
impl AnthropicPartialUsage for GatewayStreamSeams {
    fn record_partial_usage(&self, object: &StreamLoggingObject, body: &Json, chunks: &[Vec<u8>]) {
        let placeholder = match logging_state(&self.redactor, self.runtime.clock.now()) {
            Ok(placeholder) => placeholder,
            Err(error) => {
                tracing::warn!(%error, "the failed messages stream's partial usage was not recorded");
                return;
            }
        };
        let mut held = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        *object.slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(StreamLoggingState {
            logging: mem::replace(&mut *held, placeholder),
            correlation: CorrelationContext::default(),
        });
        self.runtime
            .streaming
            .partial_usage
            .record_partial_usage(object, body, chunks);
        let restored = object
            .slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(recorded) = restored {
            *held = recorded.logging;
        }
    }
}

struct NativeDispatch {
    seams: Arc<GatewayStreamSeams>,
    runtime: Arc<FailureRuntime>,
}

impl StreamFailureDispatch for NativeDispatch {
    fn dispatch_failure(
        &self,
        _object: Arc<StreamLoggingObject>,
        failure: &StreamFailure,
    ) -> StreamWork {
        let report = FailureReport {
            exception: Arc::new(failure_facts(
                failure.class(),
                failure.message().to_owned(),
                self.seams.failure.status.get().copied(),
            )),
            traceback: failure.traceback().to_owned(),
            start_time: None,
            end_time: None,
        };
        let token = self.seams.failure.jobs.token();
        let state = Arc::clone(&self.seams.state);
        let runtime = Arc::clone(&self.runtime);
        let tasks = runtime.executor.tasks.clone();
        Box::pin(tasks.track_future(async move {
            let handle = Handle::current();
            let workers = runtime.executor.tasks.clone();
            let dispatched = workers.spawn_blocking(move || {
                let _pending = token;
                let mut held = state.lock().unwrap_or_else(PoisonError::into_inner);
                handle.block_on(dispatch_stream(&runtime, &mut held, &report));
            });
            if let Err(stopped) = dispatched.await {
                tracing::error!(%stopped, "the native messages failure callbacks stopped early");
            }
        }))
    }
}

async fn dispatch_stream(
    runtime: &FailureRuntime,
    state: &mut LoggingState,
    report: &FailureReport,
) {
    let dynamic = DynamicCallbackLists::from(&state.dynamic_callbacks);
    let callbacks = FailureCallbacks {
        registry: &runtime.registry,
        dynamic: Some(&dynamic),
    };
    let mut call = FailureCall {
        state,
        record: &mut FailureRecord::default(),
        context: &mut CorrelationContext::default(),
    };
    let stamp = ResponseStamp {
        id: format!("chatcmpl-{}", Uuid::new_v4()),
        created: runtime.clock.now().timestamp(),
    };
    let deps = FailureDeps {
        stamp,
        redactor: &runtime.redactor,
        payloads: &runtime.payloads,
        clock: &runtime.clock,
        executor: &runtime.executor,
        baseline: runtime.baseline.as_deref(),
        flush: None,
        special_listeners: &[],
        deployment_listeners: &runtime.listeners,
        counters: Vec::new(),
        excluded_fields: &runtime.excluded_fields,
        privacy: runtime.privacy.current(),
    };
    dispatch_failure_handlers(&mut call, report, &callbacks, &deps, true).await;
}
