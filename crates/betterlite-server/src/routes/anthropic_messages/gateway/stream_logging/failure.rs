use std::mem;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_core::api::messages_native_stream::{StreamFailureCall, StreamFailureLogging};
use betterlite_core::api::messages_stream_logging::seams::ReportedFailure;
use betterlite_core::api::messages_stream_logging::slots::{HookFailure, PostCallFailureHook};
use betterlite_logging::dynamic_callbacks::DynamicCallbackLists;
use betterlite_logging::exporter_options::redaction::ResponseStamp;
use betterlite_logging::logging_failure::callbacks::FailureCallbacks;
use betterlite_logging::logging_failure::handlers::dispatch_failure_handlers;
use betterlite_logging::logging_failure::helper_fn::failure_handler_helper_fn;
use betterlite_logging::logging_failure::{
    FailureCall, FailureClock as _, FailureDeps, FailureRecord, FailureReport,
};
use betterlite_logging::logging_metadata::exception::failure_facts;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::CorrelationContext;
use betterlite_logging::logging_state::events::{LoggingEvent, should_run_logging};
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
use tokio::sync::OnceCell;

use super::super::port::stream::StreamServices;
use super::{GatewayStreamSeams, StreamLog, logging_object, logging_state};
use crate::pass_through_lifecycle::handler::logging::call_log_snapshot;

// The slots own the hook, so retaining the seams here would keep every stream alive.
struct DetachedHook {
    state: Arc<Mutex<LoggingState>>,
    failure_status: Arc<OnceCell<u16>>,
}

#[async_trait]
impl PostCallFailureHook for DetachedHook {
    async fn post_call_failure(
        &self,
        original_exception: &ReportedFailure,
    ) -> Result<(), HookFailure> {
        let hook = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .parked
            .on_detached_failure
            .take();
        if let Some(armed) = hook {
            let facts = failure_facts(
                &original_exception.kind,
                original_exception.message.clone(),
                self.failure_status.get().copied(),
            );
            armed.fire(Arc::clone(&self.state), &facts).await;
        }
        Ok(())
    }
}

pub(in super::super) struct StreamFailureLog {
    seams: Arc<GatewayStreamSeams>,
    services: Arc<StreamServices>,
    superseded: Arc<AtomicBool>,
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
        let lifecycle = self.lifecycle(&failure);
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
    pub(super) fn new(log: &StreamLog) -> Self {
        log.seams.slots.arm_failure_hook(Arc::new(DetachedHook {
            state: Arc::clone(&log.seams.state),
            failure_status: Arc::clone(&log.seams.failure_status),
        }));
        Self {
            seams: Arc::clone(&log.seams),
            services: Arc::clone(&log.services),
            superseded: Arc::clone(&log.superseded),
        }
    }

    fn lifecycle(&self, failure: &StreamFailure) -> StreamLifecycle {
        let runtime = &self.seams.runtime;
        let handles = &runtime.streaming;
        let dispatch = Arc::new(NativeDispatch {
            seams: Arc::clone(&self.seams),
            services: Arc::clone(&self.services),
            report: FailureReport {
                exception: Arc::new(failure_facts(
                    failure.class(),
                    failure.message().to_owned(),
                    self.seams.failure_status.get().copied(),
                )),
                traceback: failure.traceback().to_owned(),
                start_time: None,
                end_time: None,
            },
            stamp: self.services.failure_stamp(),
            prepared: Mutex::default(),
        });
        StreamLifecycle {
            tasks: runtime.tasks.clone(),
            router: Arc::clone(&handles.router),
            passthrough: Arc::clone(&runtime.passthrough),
            route: Arc::<StreamLoggingRouter>::clone(&handles.router),
            cost_injection: Arc::clone(&handles.cost_injection),
            anthropic_partial_usage: Arc::<NativeDispatch>::clone(&dispatch),
            failure_dispatch: dispatch,
            queue: Arc::clone(&handles.queue),
            binder: runtime.binder(None),
            deferred: None,
            clock: Arc::clone(&runtime.clock),
            cost_injection_enabled: false,
        }
    }
}

impl StreamServices {
    pub(in super::super) fn failure_stamp(&self) -> ResponseStamp {
        let id = (self.next_id)();
        ResponseStamp {
            id: format!("chatcmpl-{id}"),
            created: self.failure.runtime.clock.now().timestamp(),
        }
    }

    fn dependencies(&self, stamp: ResponseStamp) -> FailureDeps<'_> {
        let runtime = &self.failure.runtime;
        let privacy = runtime.privacy.current();
        FailureDeps {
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
            privacy,
        }
    }
}

struct NativeDispatch {
    seams: Arc<GatewayStreamSeams>,
    services: Arc<StreamServices>,
    report: FailureReport,
    stamp: ResponseStamp,
    prepared: Mutex<Option<Box<Prepared>>>,
}

struct Prepared {
    state: LoggingState,
    record: FailureRecord,
}

// The scheduler recovers usage on a blocking worker before it queues the callback future.
impl AnthropicPartialUsage for NativeDispatch {
    fn record_partial_usage(
        &self,
        logging_obj: &StreamLoggingObject,
        request_body: &Json,
        all_chunks: &[Vec<u8>],
    ) {
        let seams = &self.seams;
        let placeholder = match logging_state(&seams.redactor, seams.runtime.clock.now()) {
            Ok(placeholder) => placeholder,
            Err(error) => {
                tracing::warn!(%error, "the failed messages stream's partial usage was not recorded");
                return;
            }
        };
        let mut held = seams.state.lock().unwrap_or_else(PoisonError::into_inner);
        *logging_obj
            .slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(StreamLoggingState {
            logging: mem::replace(&mut *held, placeholder),
            correlation: CorrelationContext::default(),
        });
        seams.runtime.streaming.partial_usage.record_partial_usage(
            logging_obj,
            request_body,
            all_chunks,
        );
        let prepared = self.prepare(logging_obj);
        let restored = logging_obj
            .slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(recorded) = restored {
            *held = recorded.logging;
        }
        drop(held);
        *self.prepared.lock().unwrap_or_else(PoisonError::into_inner) = prepared;
    }
}

impl NativeDispatch {
    // The handlers reuse the prepared payload by exception identity. The live request keeps its parked hooks.
    fn prepare(&self, object: &StreamLoggingObject) -> Option<Box<Prepared>> {
        let deps = self.services.dependencies(self.stamp.clone());
        let mut record = FailureRecord::default();
        object.edit(&mut |state| {
            if !should_run_logging(state, LoggingEvent::AsyncFailure) {
                return;
            }
            let mut call = FailureCall {
                state,
                record: &mut record,
                context: &mut CorrelationContext::default(),
            };
            if let Err(error) = failure_handler_helper_fn(&mut call, &self.report, &deps) {
                tracing::error!(%error, "the stream failure details could not be prepared");
            }
        });
        let state = call_log_snapshot(object)?;
        Some(Box::new(Prepared { state, record }))
    }
}

impl StreamFailureDispatch for NativeDispatch {
    fn dispatch_failure(
        &self,
        _object: Arc<StreamLoggingObject>,
        _failure: &StreamFailure,
    ) -> StreamWork {
        let prepared = self
            .prepared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let services = Arc::clone(&self.services);
        let tasks = services.failure.runtime.executor.tasks.clone();
        let report = self.report.clone();
        let stamp = self.stamp.clone();
        // The worker owns the future so its event timeout cancels any outstanding callback.
        Box::pin(tasks.track_future(async move {
            let Some(mut log) = prepared else {
                tracing::warn!("the native stream failure had no callback snapshot");
                return;
            };
            let dynamic = DynamicCallbackLists::from(&log.state.dynamic_callbacks);
            let callbacks = FailureCallbacks {
                registry: &services.failure.runtime.registry,
                dynamic: Some(&dynamic),
            };
            let mut call = FailureCall {
                state: &mut log.state,
                record: &mut log.record,
                context: &mut CorrelationContext::default(),
            };
            let deps = services.dependencies(stamp);
            dispatch_failure_handlers(&mut call, &report, &callbacks, &deps, true).await;
        }))
    }
}
