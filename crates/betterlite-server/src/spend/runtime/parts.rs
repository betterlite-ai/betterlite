use std::sync::Arc;

use betterlite_auth::auth_cache::AuthCache;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::spend_queue::SpendQueueSettings;
use betterlite_db::autorouter_turn_sql::transaction::AutoRouterTurnTransaction;
use betterlite_db::baseline::flush::queue::BaselineQueue;
use betterlite_db::guardrail_usage_rollups::SharedPendingRollups;
use betterlite_db::model_usage::ModelUsageTransaction;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::queues::pod_lock::PodLockManager;
use betterlite_db::queues::pod_lock::cache::RedisLockCache;
use betterlite_db::redis_spend::events::RedisBufferEventSink;
use betterlite_db::request_usage::queues::UsageQueue;
use betterlite_db::shadow_tables::funnel::FunnelQueue;
use betterlite_db::spend_commit::daily::postgres::PostgresDailyChunks;
use betterlite_db::spend_flush::daily::DailyCommitParts;
use betterlite_db::spend_log_storage::postgres::PostgresSpendLogsWriter;
use betterlite_db::spend_queues::SpendQueueError;
use betterlite_db::spend_queues::daily::DailySpendUpdateQueue;
use betterlite_db::spend_queues::events::SpendQueueEventSink;
use betterlite_db::spend_writer::SpendWriterFailureSink;
use betterlite_db::tool_policy_store::deadline::StatementCanceller;
use betterlite_db::window_spend::sql::SqlWindowSpendLogs;
use betterlite_db::window_spend::store::WindowSpendStore;
use betterlite_models::tool_spend::ToolUsageTransaction;
use betterlite_redis::redis_cache::RedisCache;

use super::pricing::SpendPricingSource;

// The six daily queues DBSpendUpdateWriter's daily helpers charge; B1733 owns their implementation.
#[derive(Clone)]
pub struct DailyQueues {
    pub user: Arc<DailySpendUpdateQueue>,
    pub end_user: Arc<DailySpendUpdateQueue>,
    pub agent: Arc<DailySpendUpdateQueue>,
    pub team: Arc<DailySpendUpdateQueue>,
    pub org: Arc<DailySpendUpdateQueue>,
    pub tag: Arc<DailySpendUpdateQueue>,
}

impl DailyQueues {
    pub(super) fn new(
        queue: &SpendQueueSettings,
        events: &Arc<dyn SpendQueueEventSink>,
    ) -> Result<Self, SpendQueueError> {
        let [user, end_user, agent, team, org, tag] = [
            daily_queue(queue, Arc::clone(events))?,
            daily_queue(queue, Arc::clone(events))?,
            daily_queue(queue, Arc::clone(events))?,
            daily_queue(queue, Arc::clone(events))?,
            daily_queue(queue, Arc::clone(events))?,
            daily_queue(queue, Arc::clone(events))?,
        ];
        Ok(Self {
            user,
            end_user,
            agent,
            team,
            org,
            tag,
        })
    }
}

fn daily_queue(
    queue: &SpendQueueSettings,
    events: Arc<dyn SpendQueueEventSink>,
) -> Result<Arc<DailySpendUpdateQueue>, SpendQueueError> {
    Ok(Arc::new(DailySpendUpdateQueue::new(
        queue.queue_capacity,
        queue.aggregation_threshold,
        queue.flush_count,
        events,
    )?))
}

// The request-time queues the spend logs job drains, built once by the runtime: a second instance would fill while the job drains the first.
#[derive(Clone)]
pub struct SpendUsageQueues {
    pub tool_usage: Arc<UsageQueue<ToolUsageTransaction>>,
    pub model_usage: Arc<UsageQueue<ModelUsageTransaction>>,
    pub turns: Arc<UsageQueue<AutoRouterTurnTransaction>>,
    // tokio marks the permits a BaselineQueue holds as significant drops; behind a trait object every server state binding stays clear of significant_drop_tightening
    pub baseline: Arc<dyn BaselineHandle>,
    pub funnel: Arc<FunnelQueue>,
    pub guardrail_rollups: SharedPendingRollups,
}

pub trait BaselineHandle: Send + Sync {
    fn queue(&self) -> &BaselineQueue;
}

impl BaselineHandle for BaselineQueue {
    fn queue(&self) -> &BaselineQueue {
        self
    }
}

// What the composition root supplies once: the database attachment, the cache, the pricing source and every event sink.
pub struct SpendRuntimeParts {
    pub spend_logs: Option<Arc<PostgresSpendLogsWriter>>,
    pub redis: Option<Arc<RedisCache>>,
    pub pricing: Arc<dyn SpendPricingSource>,
    // the one manager start made, so the flush leader lease and the scheduled jobs share one pod owner
    pub leases: Arc<PodLockManager<RedisLockCache>>,
    pub failures: Arc<dyn SpendWriterFailureSink>,
    pub queue_events: Arc<dyn SpendQueueEventSink>,
    pub redis_events: Arc<dyn RedisBufferEventSink>,
}

// What every spend commit needs once a database is open; daily is the one retry recipe the entity, daily and tag commits share.
pub struct SpendFlushParts {
    pub store: Arc<PostgresStore>,
    pub user_api_keys: Arc<AuthCache<DualCache<LocalMemoryOps>>>,
    pub spend_counters: Arc<DualCache<LocalMemoryOps>>,
    pub daily: Arc<DailyCommitParts<PostgresDailyChunks>>,
    pub canceller: Arc<dyn StatementCanceller>,
    pub window_store: WindowSpendStore,
    pub window_logs: SqlWindowSpendLogs,
}
