use std::sync::Arc;

use betterlite_config::spend_queue::SpendQueueSettings;
use betterlite_db::baseline::flush::queue::{BaselineQueue, QueueError as BaselineQueueError};
use betterlite_db::guardrail_usage_rollups::SharedPendingRollups;
use betterlite_db::redis_spend::buffer::RedisUpdateBuffer;
use betterlite_db::redis_spend::events::RedisBufferEventSink;
use betterlite_db::redis_spend::lists::{RedisSpendLists, SpendBufferLists, SpendBufferPush};
use betterlite_db::redis_spend::publication::{RedisSpendPublisher, SpendStaging};
use betterlite_db::request_usage::queues::UsageQueue;
use betterlite_db::shadow_tables::funnel::FunnelQueue;
use betterlite_db::spend_log_storage::rows::SpendLogQueue;
use betterlite_db::spend_queues::entity::SpendUpdateQueue;
use betterlite_db::spend_queues::events::SpendQueueEventSink;
use betterlite_db::tool_discovery::ToolDiscoveryQueue;
use betterlite_db::window_queue::queue::WindowSpendUpdateQueue;
use betterlite_redis::redis_cache::RedisCache;

use super::parts::{DailyQueues, SpendUsageQueues};
use super::{SpendRuntimeError, SpendRuntimeSettings};

pub(super) struct RuntimeQueues {
    pub(super) entity: Arc<SpendUpdateQueue>,
    pub(super) daily: DailyQueues,
    pub(super) discovery: Arc<ToolDiscoveryQueue>,
    pub(super) window: Arc<WindowSpendUpdateQueue>,
    pub(super) logs: Arc<SpendLogQueue>,
    pub(super) usage: SpendUsageQueues,
}

pub(super) fn build_queues(
    settings: &SpendRuntimeSettings,
    events: &Arc<dyn SpendQueueEventSink>,
) -> Result<RuntimeQueues, SpendRuntimeError> {
    let queue = settings.queue;
    Ok(RuntimeQueues {
        entity: Arc::new(SpendUpdateQueue::new(
            queue.queue_capacity,
            queue.aggregation_threshold,
            queue.flush_count,
            Arc::clone(events),
        )?),
        daily: DailyQueues::new(&queue, events)?,
        discovery: Arc::new(ToolDiscoveryQueue::new(queue.queue_capacity)?),
        window: Arc::new(WindowSpendUpdateQueue::new(
            queue.queue_capacity,
            queue.aggregation_threshold,
            queue.flush_count,
        )?),
        logs: Arc::new(SpendLogQueue::new(settings.log_queue_bytes)),
        usage: usage_queues(&queue)?,
    })
}

// Every request usage queue takes LITELLM_ASYNCIO_QUEUE_MAXSIZE, the capacity UsageQueue::new and BaselineQueue::new document.
fn usage_queues(queue: &SpendQueueSettings) -> Result<SpendUsageQueues, SpendRuntimeError> {
    let baseline_capacity = usize::try_from(queue.queue_capacity)
        .map_err(|_negative| SpendRuntimeError::Baseline(BaselineQueueError::ZeroCapacity))?;
    Ok(SpendUsageQueues {
        tool_usage: Arc::new(UsageQueue::new(queue.queue_capacity)?),
        model_usage: Arc::new(UsageQueue::new(queue.queue_capacity)?),
        turns: Arc::new(UsageQueue::new(queue.queue_capacity)?),
        baseline: Arc::new(BaselineQueue::new(baseline_capacity)?),
        funnel: Arc::new(FunnelQueue::default()),
        guardrail_rollups: SharedPendingRollups::default(),
    })
}

pub(super) fn build_redis(
    settings: &SpendRuntimeSettings,
    cache: Option<&Arc<RedisCache>>,
    events: Arc<dyn RedisBufferEventSink>,
) -> (RedisUpdateBuffer, RedisSpendPublisher) {
    let handles = redis_lists(cache);
    let buffer = RedisUpdateBuffer {
        lists: handles.buffer,
        enabled: settings.use_redis_transaction_buffer,
        dequeue_count: settings.dequeue_count,
        events: Arc::clone(&events),
    };
    let publisher = RedisSpendPublisher {
        lists: handles.push,
        events,
        staging: SpendStaging::default(),
    };
    (buffer, publisher)
}

struct RedisListHandles {
    buffer: Option<Arc<dyn SpendBufferLists>>,
    push: Option<Arc<dyn SpendBufferPush>>,
}

fn redis_lists(cache: Option<&Arc<RedisCache>>) -> RedisListHandles {
    let Some(connected) = cache else {
        return RedisListHandles {
            buffer: None,
            push: None,
        };
    };
    let lists = Arc::new(RedisSpendLists {
        cache: Arc::clone(connected),
    });
    let buffer: Arc<dyn SpendBufferLists> = Arc::<RedisSpendLists>::clone(&lists);
    let push: Arc<dyn SpendBufferPush> = lists;
    RedisListHandles {
        buffer: Some(buffer),
        push: Some(push),
    }
}
