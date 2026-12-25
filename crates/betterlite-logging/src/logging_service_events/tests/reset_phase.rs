use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use betterlite_db::budget_reset_policy::phase_failure::{
    PhaseFailureEvent, PhaseFailureSink, RESET_BUDGET_JOB_SERVICE,
};
use betterlite_db::identity_budget_reset::service_hooks::{PhaseSuccessEvent, PhaseSuccessSink};
use betterlite_models::decisions::Json;
use chrono::{DateTime, FixedOffset, Utc};
use serde_json::Number;

use crate::logging_service_events::pipeline::{PipelineConfig, ServicePipeline};
use crate::logging_service_events::pod_lock::PipelineSlot;
use crate::logging_service_events::sink::{ServiceEventError, ServiceEventSink};
use crate::logging_service_events::types::{ServiceEvent, ServiceType};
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

fn moment() -> DateTime<FixedOffset> {
    DateTime::parse_from_rfc3339("2026-12-20T01:02:03+00:00").unwrap()
}

fn instant(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .unwrap()
        .with_timezone(&Utc)
}

fn start_pipeline(sink: Arc<RecordingSink>) -> Arc<ServicePipeline> {
    Arc::new(
        ServicePipeline::start(PipelineConfig {
            settings: WorkerSettings::default(),
            clock: Arc::new(FixedClock(moment())),
            sink,
            registry: Arc::new(RwLock::new(CallbackRegistry::new(8))),
        })
        .unwrap(),
    )
}

fn recording_pipeline() -> (Arc<RecordingSink>, Arc<ServicePipeline>, PipelineSlot) {
    let sink = Arc::new(RecordingSink::default());
    let pipeline = start_pipeline(Arc::clone(&sink));
    let slot = PipelineSlot {
        pipeline: Arc::default(),
    };
    let Ok(()) = slot.pipeline.set(Arc::clone(&pipeline)) else {
        panic!("the slot starts empty");
    };
    (sink, pipeline, slot)
}

#[tokio::test]
async fn reset_phase_success_reaches_the_pipeline() {
    let (sink, pipeline, slot) = recording_pipeline();
    let start = instant("2026-12-20T00:00:00Z");
    let end = instant("2026-12-20T00:00:02.500Z");
    let event_metadata = BTreeMap::from([
        ("num_keys_found", Json::Number(Number::from(4_u64))),
        ("num_keys_updated", Json::Number(Number::from(3_u64))),
        ("num_keys_failed", Json::Number(Number::from(1_u64))),
    ]);
    PhaseSuccessSink::emit(
        &slot,
        PhaseSuccessEvent {
            service: RESET_BUDGET_JOB_SERVICE,
            call_type: "reset_budget_keys".to_owned(),
            duration_seconds: 2.5_f64,
            start_time: start,
            end_time: end,
            event_metadata,
        },
    );
    let report = pipeline.stop().await;
    assert_eq!(report.accepted, 1);
    assert_eq!(report.completed, 1);
    let recorded = sink.0.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    let event = &recorded[0];
    assert_eq!(event.call_id, "");
    assert_eq!(event.start_time, start.fixed_offset());
    assert_eq!(event.end_time, end.fixed_offset());
    assert!(!event.payload.is_error);
    assert_eq!(event.payload.error, None);
    assert_eq!(event.payload.service, ServiceType::ResetBudgetJob);
    assert_eq!(event.payload.duration.to_bits(), 2.5_f64.to_bits());
    assert_eq!(event.payload.call_type, "reset_budget_keys");
    assert_eq!(event.payload.caller, None);
    assert_eq!(
        serde_json::to_string(&event.payload).unwrap(),
        r#"{"is_error":false,"error":null,"service":"reset_budget_job","duration":2.5,"call_type":"reset_budget_keys","caller":null,"event_metadata":{"num_keys_failed":1,"num_keys_found":4,"num_keys_updated":3}}"#
    );
}

#[tokio::test]
async fn reset_phase_failure_carries_the_error() {
    let (sink, pipeline, slot) = recording_pipeline();
    let start = instant("2026-12-20T00:00:00Z");
    let end = instant("2026-12-20T00:00:00.250Z");
    let event_metadata = BTreeMap::from([("num_keys_found", Json::Number(Number::from(7_u64)))]);
    PhaseFailureSink::emit(
        &slot,
        PhaseFailureEvent {
            service: RESET_BUDGET_JOB_SERVICE,
            call_type: "reset_budget_keys".to_owned(),
            error: "database unavailable".to_owned(),
            duration_seconds: 0.25_f64,
            start_time: start,
            end_time: end,
            event_metadata,
        },
    );
    let report = pipeline.stop().await;
    assert_eq!(report.accepted, 1);
    assert_eq!(report.completed, 1);
    let recorded = sink.0.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    let event = &recorded[0];
    assert_eq!(event.start_time, start.fixed_offset());
    assert_eq!(event.end_time, end.fixed_offset());
    assert!(event.payload.is_error);
    assert_eq!(event.payload.error.as_deref(), Some("database unavailable"));
    assert_eq!(event.payload.service, ServiceType::ResetBudgetJob);
    assert_eq!(event.payload.duration.to_bits(), 0.25_f64.to_bits());
    assert_eq!(event.payload.call_type, "reset_budget_keys");
    assert_eq!(
        serde_json::to_string(&event.payload).unwrap(),
        r#"{"is_error":true,"error":"database unavailable","service":"reset_budget_job","duration":0.25,"call_type":"reset_budget_keys","caller":null,"event_metadata":{"num_keys_found":7}}"#
    );
}

#[tokio::test]
async fn reset_phase_events_wait_for_a_pipeline() {
    let slot = PipelineSlot {
        pipeline: Arc::default(),
    };
    let start = instant("2026-12-20T00:00:00Z");
    PhaseSuccessSink::emit(
        &slot,
        PhaseSuccessEvent {
            service: RESET_BUDGET_JOB_SERVICE,
            call_type: "reset_budget_keys".to_owned(),
            duration_seconds: 0.0_f64,
            start_time: start,
            end_time: start,
            event_metadata: BTreeMap::new(),
        },
    );
    PhaseFailureSink::emit(
        &slot,
        PhaseFailureEvent {
            service: RESET_BUDGET_JOB_SERVICE,
            call_type: "reset_budget_users".to_owned(),
            error: "boom".to_owned(),
            duration_seconds: 0.0_f64,
            start_time: start,
            end_time: start,
            event_metadata: BTreeMap::new(),
        },
    );
    let sink = Arc::new(RecordingSink::default());
    let pipeline = start_pipeline(Arc::clone(&sink));
    let Ok(()) = slot.pipeline.set(Arc::clone(&pipeline)) else {
        panic!("the slot starts empty");
    };
    let report = pipeline.stop().await;
    assert_eq!(report.accepted, 0);
    assert!(sink.0.lock().unwrap().is_empty());
}
