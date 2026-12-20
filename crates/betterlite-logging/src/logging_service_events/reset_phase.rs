use betterlite_db::budget_reset_policy::phase_failure::{
    EventMetadata, PhaseFailureEvent, PhaseFailureSink,
};
use betterlite_db::identity_budget_reset::service_hooks::{PhaseSuccessEvent, PhaseSuccessSink};
use chrono::{DateTime, Utc};
use indexmap::IndexMap;

use crate::logging_service_events::pipeline::ServicePipeline;
use crate::logging_service_events::pod_lock::PipelineSlot;
use crate::logging_service_events::types::{
    ServiceEvent, ServiceEventMetadata, ServiceLoggerPayload, ServiceType,
};

#[derive(Debug)]
enum PhaseRecord {
    Success(PhaseSuccessEvent),
    Failure(PhaseFailureEvent),
}

struct PhaseDetails {
    call_type: String,
    error: Option<String>,
    duration_seconds: f64,
    start_time: DateTime<Utc>,
    end_time: DateTime<Utc>,
    event_metadata: EventMetadata,
}

impl PhaseSuccessSink for PipelineSlot {
    fn emit(&self, event: PhaseSuccessEvent) {
        if let Some(pipeline) = self.installed(&event) {
            record_phase(pipeline, PhaseRecord::Success(event));
        }
    }
}

impl PhaseFailureSink for PipelineSlot {
    fn emit(&self, event: PhaseFailureEvent) {
        if let Some(pipeline) = self.installed(&event) {
            record_phase(pipeline, PhaseRecord::Failure(event));
        }
    }
}

fn record_phase(pipeline: &ServicePipeline, event: PhaseRecord) {
    let details = phase_details(event);
    let payload = phase_payload(
        details.call_type,
        details.error,
        details.duration_seconds,
        details.event_metadata,
    );
    pipeline.record(ServiceEvent {
        call_id: String::new(),
        payload,
        start_time: details.start_time.fixed_offset(),
        end_time: details.end_time.fixed_offset(),
    });
}

fn phase_details(event: PhaseRecord) -> PhaseDetails {
    match event {
        PhaseRecord::Success(event) => PhaseDetails {
            call_type: event.call_type,
            error: None,
            duration_seconds: event.duration_seconds,
            start_time: event.start_time,
            end_time: event.end_time,
            event_metadata: event.event_metadata,
        },
        PhaseRecord::Failure(event) => PhaseDetails {
            call_type: event.call_type,
            error: Some(event.error),
            duration_seconds: event.duration_seconds,
            start_time: event.start_time,
            end_time: event.end_time,
            event_metadata: event.event_metadata,
        },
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
