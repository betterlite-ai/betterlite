use std::sync::{Arc, Mutex, PoisonError, RwLock};

use betterlite_db::queues::pod_lock::{PodLockCallType, PodLockEvent, PodLockEventSink as _};
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;
use rstest::rstest;

use crate::logging_service_events::pipeline::{PipelineConfig, ServicePipeline};
use crate::logging_service_events::pod_lock::PipelineSlot;
use crate::logging_service_events::sink::{ServiceEventError, ServiceEventSink};
use crate::logging_service_events::types::{
    ServiceEvent, ServiceEventMetadata, ServiceLoggerPayload, ServiceType,
};
use crate::logging_success::ports::SuccessClock;
use crate::registry::CallbackRegistry;
use crate::worker::WorkerSettings;

struct FixedClock(DateTime<FixedOffset>);

impl SuccessClock for FixedClock {
    fn now(&self) -> DateTime<FixedOffset> {
        self.0
    }
}

#[derive(Default)]
struct RecordingSink(Mutex<Vec<ServiceEvent>>);

impl ServiceEventSink for RecordingSink {
    fn emit(&self, event: &ServiceEvent) -> Result<(), ServiceEventError> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event.clone());
        Ok(())
    }
}

#[rstest]
#[case(
    PodLockCallType::Acquired,
    "_emit_acquired_lock_event",
    1.0_f64,
    60.0_f64
)]
#[case(
    PodLockCallType::Released,
    "_emit_released_lock_event",
    0.0_f64,
    17.0_f64
)]
#[tokio::test]
async fn delivers_pod_lock_service_events(
    #[case] call_type: PodLockCallType,
    #[case] name: &str,
    #[case] gauge: f64,
    #[case] duration: f64,
) {
    let now = DateTime::parse_from_rfc3339("2026-11-18T12:34:56+01:00").unwrap();
    let sink = Arc::new(RecordingSink::default());
    let pipeline = ServicePipeline::start(PipelineConfig {
        settings: WorkerSettings::default(),
        clock: Arc::new(FixedClock(now)),
        sink: Arc::<RecordingSink>::clone(&sink),
        registry: Arc::new(RwLock::new(CallbackRegistry::new(8))),
    })
    .unwrap();
    pipeline.emit(PodLockEvent {
        call_type,
        gauge_labels: "spend:pod-1".to_owned(),
        gauge_value: gauge,
        duration_seconds: duration,
    });
    let report = pipeline.stop().await;
    assert_eq!(report.accepted, 1);
    assert_eq!(report.completed, 1);
    let recorded = sink.0.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    assert_event(&recorded[0], name, gauge, duration, now);
}

fn assert_event(
    event: &ServiceEvent,
    name: &str,
    gauge: f64,
    duration: f64,
    now: DateTime<FixedOffset>,
) {
    assert_eq!(
        *event,
        ServiceEvent {
            call_id: String::new(),
            payload: ServiceLoggerPayload {
                is_error: false,
                error: None,
                service: ServiceType::PodLockManager,
                duration,
                call_type: name.to_owned(),
                caller: None,
                event_metadata: Some(ServiceEventMetadata {
                    gauge_labels: Some("spend:pod-1".to_owned()),
                    gauge_value: Some(gauge),
                    fields: IndexMap::new(),
                }),
            },
            start_time: now,
            end_time: now,
        }
    );
}

fn recording_pipeline(now: DateTime<FixedOffset>) -> (Arc<RecordingSink>, Arc<ServicePipeline>) {
    let sink = Arc::new(RecordingSink::default());
    let pipeline = ServicePipeline::start(PipelineConfig {
        settings: WorkerSettings::default(),
        clock: Arc::new(FixedClock(now)),
        sink: Arc::<RecordingSink>::clone(&sink),
        registry: Arc::new(RwLock::new(CallbackRegistry::new(8))),
    })
    .unwrap();
    (sink, Arc::new(pipeline))
}

fn released_event() -> PodLockEvent {
    PodLockEvent {
        call_type: PodLockCallType::Released,
        gauge_labels: "spend:pod-1".to_owned(),
        gauge_value: 0.0_f64,
        duration_seconds: 60.0_f64,
    }
}

#[tokio::test]
async fn pipeline_slot_without_a_pipeline_reaches_nothing() {
    let now = DateTime::parse_from_rfc3339("2026-11-18T12:34:56+01:00").unwrap();
    let (sink, pipeline) = recording_pipeline(now);
    let slot = PipelineSlot {
        pipeline: Arc::default(),
    };
    slot.emit(released_event());
    // the slot keeps nothing, so a pipeline set afterwards never sees the earlier event
    let Ok(()) = slot.pipeline.set(Arc::clone(&pipeline)) else {
        panic!("the slot starts empty");
    };
    let report = pipeline.stop().await;
    assert_eq!(report.accepted, 0);
    assert!(sink.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn pipeline_slot_forwards_a_released_lock_event_once_set() {
    let now = DateTime::parse_from_rfc3339("2026-11-18T12:34:56+01:00").unwrap();
    let (sink, pipeline) = recording_pipeline(now);
    let slot = PipelineSlot {
        pipeline: Arc::default(),
    };
    let Ok(()) = slot.pipeline.set(Arc::clone(&pipeline)) else {
        panic!("the slot starts empty");
    };
    slot.emit(released_event());
    let report = pipeline.stop().await;
    assert_eq!(report.accepted, 1);
    assert_eq!(report.completed, 1);
    let recorded = sink.0.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].payload.service, ServiceType::PodLockManager);
    assert_event(
        &recorded[0],
        "_emit_released_lock_event",
        0.0_f64,
        60.0_f64,
        now,
    );
}
