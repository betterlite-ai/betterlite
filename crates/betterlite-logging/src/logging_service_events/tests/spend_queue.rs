use std::sync::{Arc, Mutex, PoisonError, RwLock};

use betterlite_db::redis_spend::events::{RedisBufferEvent, RedisBufferEventSink};
use betterlite_db::redis_spend::keys::SpendBufferQueue;
use betterlite_db::spend_queues::events::{
    SpendQueueEvent, SpendQueueEventSink, SpendQueueService,
};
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

fn moment() -> DateTime<FixedOffset> {
    DateTime::parse_from_rfc3339("2026-12-19T08:09:10+00:00").unwrap()
}

// A slot already holding a pipeline over a recording sink, as the logging wiring leaves it.
fn filled_slot() -> (Arc<RecordingSink>, Arc<ServicePipeline>, PipelineSlot) {
    let sink = Arc::new(RecordingSink::default());
    let pipeline = Arc::new(
        ServicePipeline::start(PipelineConfig {
            settings: WorkerSettings::default(),
            clock: Arc::new(FixedClock(moment())),
            sink: Arc::<RecordingSink>::clone(&sink),
            registry: Arc::new(RwLock::new(CallbackRegistry::new(8))),
        })
        .unwrap(),
    );
    let slot = PipelineSlot {
        pipeline: Arc::default(),
    };
    let Ok(()) = slot.pipeline.set(Arc::clone(&pipeline)) else {
        panic!("the slot starts empty");
    };
    (sink, pipeline, slot)
}

fn gauge_event(service: ServiceType, label: &str, size: f64) -> ServiceEvent {
    ServiceEvent {
        call_id: String::new(),
        payload: ServiceLoggerPayload {
            is_error: false,
            error: None,
            service,
            duration: 0.0_f64,
            call_type: "_emit_new_item_added_to_queue_event".to_owned(),
            caller: None,
            event_metadata: Some(ServiceEventMetadata {
                gauge_labels: Some(label.to_owned()),
                gauge_value: Some(size),
                fields: IndexMap::new(),
            }),
        },
        start_time: moment(),
        end_time: moment(),
    }
}

#[rstest]
#[case::spend_update(
    SpendQueueService::InMemorySpendUpdateQueue,
    ServiceType::InMemorySpendUpdateQueue,
    "in_memory_spend_update_queue"
)]
#[case::daily_spend_update(
    SpendQueueService::InMemoryDailySpendUpdateQueue,
    ServiceType::InMemoryDailySpendUpdateQueue,
    "in_memory_daily_spend_update_queue"
)]
#[tokio::test]
async fn spend_queue_events_record_the_in_memory_queue_size(
    #[case] queue: SpendQueueService,
    #[case] service: ServiceType,
    #[case] label: &str,
) {
    let (sink, pipeline, slot) = filled_slot();
    SpendQueueEventSink::emit(
        &slot,
        SpendQueueEvent {
            service: queue,
            queue_size: 7,
        },
    );
    let report = pipeline.stop().await;
    assert_eq!(report.accepted, 1);
    assert_eq!(report.completed, 1);
    let recorded = sink.0.lock().unwrap();
    assert_eq!(*recorded, vec![gauge_event(service, label, 7.0_f64)]);
}

#[rstest]
#[case::entity(
    SpendBufferQueue::Entity,
    ServiceType::RedisSpendUpdateQueue,
    "redis_spend_update_queue"
)]
#[case::daily_user(
    SpendBufferQueue::DailyUser,
    ServiceType::RedisDailySpendUpdateQueue,
    "redis_daily_spend_update_queue"
)]
#[case::daily_team(
    SpendBufferQueue::DailyTeam,
    ServiceType::RedisDailyTeamSpendUpdateQueue,
    "redis_daily_team_spend_update_queue"
)]
#[case::daily_org(
    SpendBufferQueue::DailyOrg,
    ServiceType::RedisDailyOrgSpendUpdateQueue,
    "redis_daily_org_spend_update_queue"
)]
#[case::daily_end_user(
    SpendBufferQueue::DailyEndUser,
    ServiceType::RedisDailyEndUserQueue,
    "redis_daily_end_user_spend_update_queue"
)]
#[case::daily_agent(
    SpendBufferQueue::DailyAgent,
    ServiceType::RedisDailyAgentQueue,
    "redis_daily_agent_spend_update_queue"
)]
#[case::window(
    SpendBufferQueue::Window,
    ServiceType::RedisWindowSpendUpdateQueue,
    "redis_window_spend_update_queue"
)]
#[case::daily_tag(
    SpendBufferQueue::DailyTag,
    ServiceType::RedisDailyTagSpendUpdateQueue,
    "redis_daily_tag_spend_update_queue"
)]
#[tokio::test]
async fn spend_queue_events_record_the_redis_buffer_length(
    #[case] queue: SpendBufferQueue,
    #[case] service: ServiceType,
    #[case] label: &str,
) {
    let (sink, pipeline, slot) = filled_slot();
    RedisBufferEventSink::emit(
        &slot,
        RedisBufferEvent {
            queue,
            queue_size: 3_i64,
        },
    );
    let report = pipeline.stop().await;
    assert_eq!(report.accepted, 1);
    assert_eq!(report.completed, 1);
    let recorded = sink.0.lock().unwrap();
    assert_eq!(*recorded, vec![gauge_event(service, label, 3.0_f64)]);
}

#[tokio::test]
async fn spend_queue_events_drop_while_the_slot_is_empty() {
    let (sink, pipeline, _filled) = filled_slot();
    let empty = PipelineSlot {
        pipeline: Arc::default(),
    };
    SpendQueueEventSink::emit(
        &empty,
        SpendQueueEvent {
            service: SpendQueueService::InMemorySpendUpdateQueue,
            queue_size: 1,
        },
    );
    RedisBufferEventSink::emit(
        &empty,
        RedisBufferEvent {
            queue: SpendBufferQueue::Entity,
            queue_size: 1_i64,
        },
    );
    // the empty slot keeps nothing, so a pipeline set afterwards never sees the earlier events
    let Ok(()) = empty.pipeline.set(Arc::clone(&pipeline)) else {
        panic!("the slot starts empty");
    };
    let report = pipeline.stop().await;
    assert_eq!(report.accepted, 0);
    assert!(sink.0.lock().unwrap().is_empty());
}
