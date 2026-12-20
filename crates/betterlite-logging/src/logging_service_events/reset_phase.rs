use betterlite_db::budget_reset_policy::phase_failure::{
    EventMetadata, PhaseFailureEvent, PhaseFailureSink,
};
use betterlite_db::identity_budget_reset::service_hooks::{PhaseSuccessEvent, PhaseSuccessSink};
use indexmap::IndexMap;

use crate::logging_service_events::pod_lock::PipelineSlot;
use crate::logging_service_events::types::{
    ServiceEvent, ServiceEventMetadata, ServiceLoggerPayload, ServiceType,
};

impl PhaseSuccessSink for PipelineSlot {
    fn emit(&self, event: PhaseSuccessEvent) {
        if let Some(pipeline) = self.installed(&event) {
            let start_time = event.start_time.fixed_offset();
            let end_time = event.end_time.fixed_offset();
            let payload = phase_payload(
                event.call_type,
                None,
                event.duration_seconds,
                event.event_metadata,
            );
            pipeline.record(ServiceEvent {
                call_id: String::new(),
                payload,
                start_time,
                end_time,
            });
        }
    }
}

impl PhaseFailureSink for PipelineSlot {
    fn emit(&self, event: PhaseFailureEvent) {
        if let Some(pipeline) = self.installed(&event) {
            let start_time = event.start_time.fixed_offset();
            let end_time = event.end_time.fixed_offset();
            let payload = phase_payload(
                event.call_type,
                Some(event.error),
                event.duration_seconds,
                event.event_metadata,
            );
            pipeline.record(ServiceEvent {
                call_id: String::new(),
                payload,
                start_time,
                end_time,
            });
        }
    }
}

fn phase_payload(
    call_type: String,
    error: Option<String>,
    duration_seconds: f64,
    event_metadata: EventMetadata,
) -> ServiceLoggerPayload {
    let mut fields = IndexMap::new();
    for (key, value) in event_metadata {
        fields.insert(key.to_owned(), value);
    }
    let metadata = ServiceEventMetadata {
        gauge_labels: None,
        gauge_value: None,
        fields,
    };
    ServiceLoggerPayload {
        is_error: error.is_some(),
        error,
        service: ServiceType::ResetBudgetJob,
        duration: duration_seconds,
        call_type,
        caller: None,
        event_metadata: Some(metadata),
    }
}
