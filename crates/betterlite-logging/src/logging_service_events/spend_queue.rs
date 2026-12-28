use betterlite_db::redis_spend::events::{
    REDIS_BUFFER_EVENT_CALL_TYPE, RedisBufferEvent, RedisBufferEventSink,
};
use betterlite_db::redis_spend::keys::SpendBufferQueue;
use betterlite_db::spend_queues::events::{
    SpendQueueEvent, SpendQueueEventSink, SpendQueueService,
};
use indexmap::IndexMap;

use crate::logging_service_events::pipeline::ServicePipeline;
use crate::logging_service_events::pod_lock::{PipelineSlot, record_gauge};
use crate::logging_service_events::types::wire_names;
use crate::logging_service_events::types::{ServiceEventMetadata, ServiceType};

impl SpendQueueEventSink for ServicePipeline {
    fn emit(&self, event: SpendQueueEvent) {
        let size = u32::try_from(event.queue_size).unwrap_or(u32::MAX);
        record_queue_size(self, memory_service(event.service), f64::from(size));
    }
}

impl RedisBufferEventSink for ServicePipeline {
    fn emit(&self, event: RedisBufferEvent) {
        let size = i32::try_from(event.queue_size).unwrap_or(i32::MAX);
        record_queue_size(self, buffer_service(event.queue), f64::from(size));
    }
}

const fn memory_service(queue: SpendQueueService) -> ServiceType {
    match queue {
        SpendQueueService::InMemorySpendUpdateQueue => ServiceType::InMemorySpendUpdateQueue,
        SpendQueueService::InMemoryDailySpendUpdateQueue => {
            ServiceType::InMemoryDailySpendUpdateQueue
        }
    }
}

// redis_update_buffer's list to service map: each Redis list reports under its own service type.
const fn buffer_service(queue: SpendBufferQueue) -> ServiceType {
    match queue {
        SpendBufferQueue::Entity => ServiceType::RedisSpendUpdateQueue,
        SpendBufferQueue::DailyUser => ServiceType::RedisDailySpendUpdateQueue,
        SpendBufferQueue::DailyTeam => ServiceType::RedisDailyTeamSpendUpdateQueue,
        SpendBufferQueue::DailyOrg => ServiceType::RedisDailyOrgSpendUpdateQueue,
        SpendBufferQueue::DailyEndUser => ServiceType::RedisDailyEndUserQueue,
        SpendBufferQueue::DailyAgent => ServiceType::RedisDailyAgentQueue,
        SpendBufferQueue::Window => ServiceType::RedisWindowSpendUpdateQueue,
        SpendBufferQueue::DailyTag => ServiceType::RedisDailyTagSpendUpdateQueue,
    }
}

impl SpendQueueEventSink for PipelineSlot {
    fn emit(&self, event: SpendQueueEvent) {
        if let Some(pipeline) = self.installed(&event) {
            SpendQueueEventSink::emit(pipeline, event);
        }
    }
}

impl RedisBufferEventSink for PipelineSlot {
    fn emit(&self, event: RedisBufferEvent) {
        if let Some(pipeline) = self.installed(&event) {
            RedisBufferEventSink::emit(pipeline, event);
        }
    }
}

// _emit_new_item_added_to_queue_event: duration zero, the queue's service as the gauge label and its size as the gauge value.
fn record_queue_size(pipeline: &ServicePipeline, service: ServiceType, size: f64) {
    record_gauge(
        pipeline,
        service,
        REDIS_BUFFER_EVENT_CALL_TYPE,
        0.0_f64,
        ServiceEventMetadata {
            gauge_labels: Some(wire_names::as_str(service).to_owned()),
            gauge_value: Some(size),
            fields: IndexMap::new(),
        },
    );
}
