#![allow(
    clippy::disallowed_types,
    reason = "PipelineSlot holds the server's service pipeline, which the logging wiring sets once after the lifespan start returns"
)]

use std::fmt::Debug;
use std::sync::{Arc, OnceLock};

use betterlite_db::queues::pod_lock::{PodLockEvent, PodLockEventSink};

use crate::logging_service_events::pipeline::ServicePipeline;
use crate::logging_service_events::types::{
    ServiceEvent, ServiceEventMetadata, ServiceLoggerPayload, ServiceType,
};

// The lock manager and the spend queues are made before the server's pipeline exists, so their events wait on this slot.
pub struct PipelineSlot {
    pub pipeline: Arc<OnceLock<Arc<ServicePipeline>>>,
}

impl PipelineSlot {
    // An event sent while the slot is empty is dropped; nothing replays it once the pipeline arrives.
    pub(super) fn installed<Event>(&self, event: &Event) -> Option<&ServicePipeline>
    where
        Event: Debug,
    {
        let pipeline = self.pipeline.get().map(Arc::as_ref);
        if pipeline.is_none() {
            tracing::debug!(
                ?event,
                "no service pipeline is installed yet, so the service event is not recorded"
            );
        }
        pipeline
    }
}

impl PodLockEventSink for PipelineSlot {
    fn emit(&self, event: PodLockEvent) {
        if let Some(pipeline) = self.installed(&event) {
            pipeline.emit(event);
        }
    }
}

impl PodLockEventSink for ServicePipeline {
    fn emit(&self, event: PodLockEvent) {
        self.record_gauge(
            ServiceType::PodLockManager,
            event.call_type.as_str(),
            event.duration_seconds,
            ServiceEventMetadata {
                gauge_labels: Some(event.gauge_labels),
                gauge_value: Some(event.gauge_value),
            },
        );
    }
}

impl ServicePipeline {
    // async_service_success_hook with gauge metadata: the pod lock and spend queue sinks record their events this one way.
    pub(super) fn record_gauge(
        &self,
        service: ServiceType,
        call_type: &str,
        duration: f64,
        metadata: ServiceEventMetadata,
    ) {
        let now = self.clock.now();
        self.record(ServiceEvent {
            call_id: String::new(),
            payload: ServiceLoggerPayload {
                is_error: false,
                error: None,
                service,
                duration,
                call_type: call_type.to_owned(),
                caller: None,
                event_metadata: Some(metadata),
            },
            start_time: now,
            end_time: now,
        });
    }
}
