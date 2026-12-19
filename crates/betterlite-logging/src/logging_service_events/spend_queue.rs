use betterlite_db::redis_spend::events::{
    REDIS_BUFFER_EVENT_CALL_TYPE, RedisBufferEvent, RedisBufferEventSink,
};
use betterlite_db::redis_spend::keys::SpendBufferQueue;
use betterlite_db::spend_queues::events::{
    SpendQueueEvent, SpendQueueEventSink, SpendQueueService,
};

use crate::logging_service_events::pipeline::ServicePipeline;
use crate::logging_service_events::pod_lock::PipelineSlot;
use crate::logging_service_events::types::wire_names;
use crate::logging_service_events::types::{ServiceEventMetadata, ServiceType};

impl SpendQueueEventSink for ServicePipeline {
    fn emit(&self, event: SpendQueueEvent) {
        let service = match event.service {
            SpendQueueService::InMemorySpendUpdateQueue => ServiceType::InMemorySpendUpdateQueue,
            SpendQueueService::InMemoryDailySpendUpdateQueue => {
                ServiceType::InMemoryDailySpendUpdateQueue
            }
        };
        let size = u32::try_from(event.queue_size).unwrap_or(u32::MAX);
        record_queue_size(self, service, f64::from(size));
    }
}

impl RedisBufferEventSink for ServicePipeline {
    fn emit(&self, event: RedisBufferEvent) {
        let service = match event.queue {
            SpendBufferQueue::Entity => ServiceType::RedisSpendUpdateQueue,
            SpendBufferQueue::DailyUser => ServiceType::RedisDailySpendUpdateQueue,
            SpendBufferQueue::DailyTeam => ServiceType::RedisDailyTeamSpendUpdateQueue,
            SpendBufferQueue::DailyOrg => ServiceType::RedisDailyOrgSpendUpdateQueue,
            SpendBufferQueue::DailyEndUser => ServiceType::RedisDailyEndUserQueue,
            SpendBufferQueue::DailyAgent => ServiceType::RedisDailyAgentQueue,
            SpendBufferQueue::Window => ServiceType::RedisWindowSpendUpdateQueue,
            SpendBufferQueue::DailyTag => ServiceType::RedisDailyTagSpendUpdateQueue,
        };
        let size = i32::try_from(event.queue_size).unwrap_or(i32::MAX);
        record_queue_size(self, service, f64::from(size));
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
    pipeline.record_gauge(
        service,
        REDIS_BUFFER_EVENT_CALL_TYPE,
        0.0_f64,
        ServiceEventMetadata {
            gauge_labels: Some(wire_names::as_str(service).to_owned()),
            gauge_value: Some(size),
        },
    );
}
