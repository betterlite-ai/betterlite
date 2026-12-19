#![allow(
    clippy::disallowed_types,
    reason = "PipelineSlot holds the server's service pipeline, which the logging wiring sets once after the lifespan start returns"
)]

use std::sync::{Arc, OnceLock};

use betterlite_db::queues::pod_lock::{PodLockEvent, PodLockEventSink};

use crate::logging_service_events::pipeline::ServicePipeline;
use crate::logging_service_events::types::{
    ServiceEvent, ServiceEventMetadata, ServiceLoggerPayload, ServiceType,
};

// The lock manager is made before the server's pipeline exists, so its events wait on this slot.
pub struct PipelineSlot {
    pub pipeline: Arc<OnceLock<Arc<ServicePipeline>>>,
}

impl PodLockEventSink for PipelineSlot {
    fn emit(&self, event: PodLockEvent) {
        let Some(pipeline) = self.pipeline.get() else {
            tracing::debug!(
                ?event,
                "no service pipeline is installed yet, so the pod lock event is not recorded"
            );
            return;
        };
        pipeline.emit(event);
    }
}

impl PodLockEventSink for ServicePipeline {
    fn emit(&self, event: PodLockEvent) {
        let now = self.clock.now();
        self.record(ServiceEvent {
            call_id: String::new(),
            payload: ServiceLoggerPayload {
                is_error: false,
                error: None,
                service: ServiceType::PodLockManager,
                duration: event.duration_seconds,
                call_type: event.call_type.as_str().to_owned(),
                caller: None,
                event_metadata: Some(ServiceEventMetadata {
                    gauge_labels: Some(event.gauge_labels),
                    gauge_value: Some(event.gauge_value),
                }),
            },
            start_time: now,
            end_time: now,
        });
    }
}
