#![expect(
    clippy::disallowed_types,
    reason = "RuntimeSpendPass reads Started.spend_runtime, the OnceLock slot the lifespan start fills once the spend runtime is installed"
)]

use std::sync::{Arc, OnceLock, PoisonError};

use betterlite_db::entity_spend_commit::EntityTableError;
use betterlite_db::entity_spend_commit::balances::PostgresEntityTables;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::redis_spend::publication::SpendUpdateQueues;
use betterlite_db::spend_commit::policy::SpendRetryPolicy;
use betterlite_db::spend_commit::transaction::SpendDeadline;
use betterlite_db::spend_flush::discovery::PostgresToolDiscovery;
use betterlite_db::spend_flush::memory::{DailySpendQueues, MemoryFlushError, MemorySpendFlush};
use betterlite_db::spend_flush::redis::leader::dispatch::SpendFlushPass as _;
use betterlite_db::spend_flush::redis::leader::{RedisFlushError, RedisSpendFlush};
use betterlite_db::spend_flush::window::PostgresWindowSpend;
use betterlite_db::tool_policy_store::deadline::StatementBounds;
use betterlite_db::tool_policy_store::records::UuidToolIdGenerator;
use betterlite_db::window_spend::sql::SqlWindowSpendLogs;
use betterlite_server::spend::runtime::SpendRuntime;
use betterlite_server::spend::runtime::parts::SpendFlushParts;
use betterlite_server_ops::tool_policy_routes::state::STATEMENT_DEADLINE;
use tokio_util::sync::CancellationToken;

use super::reset_caches::{ResetCacheError, ResetCaches};
use crate::background_jobs::bodies::error::JobBodyError;
use crate::background_jobs::bodies::ports::SpendFlushPassPort;
use crate::job_scheduler::BoxFuture;

pub(crate) mod tests;

#[derive(Debug, thiserror::Error)]
pub enum SpendFlushError {
    #[error("the in-memory spend flush failed")]
    Memory(#[source] Box<MemoryFlushError<EntityTableError, ResetCacheError>>),
    #[error("the redis spend flush failed")]
    Redis(#[source] Box<RedisFlushError>),
}

// db_update_spend_transaction_handler's two branches, picked by use_redis_transaction_buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpendBuffer {
    Redis,
    Memory,
}

// What the passes commit through, built once per call over the runtime and the attached parts.
struct PassWriters<'run> {
    entity: PostgresEntityTables<'run>,
    cache: ResetCaches,
    policy: SpendRetryPolicy<'run>,
    window: PostgresWindowSpend<'run, SqlWindowSpendLogs>,
    published: SpendUpdateQueues<'run>,
}

// db_update_spend_transaction_handler: one pass per call, the one the buffer names.
pub async fn commit_spend(
    runtime: &SpendRuntime,
    flush: &SpendFlushParts,
    buffer: SpendBuffer,
    retries: u32,
) -> Result<(), SpendFlushError> {
    let writers = PassWriters {
        entity: PostgresEntityTables {
            store: PostgresStore::clone(&flush.store),
            clock: &*flush.daily.clock,
            deadline: SpendDeadline::SOURCE,
        },
        cache: ResetCaches {
            spend_counters: Arc::clone(&flush.spend_counters),
            user_api_keys: Arc::clone(&flush.user_api_keys),
        },
        policy: SpendRetryPolicy {
            retries,
            clock: &*flush.daily.clock,
            jitter: &*flush.daily.jitter,
            pause: &*flush.daily.pause,
            failures: &*flush.daily.failures,
        },
        window: PostgresWindowSpend {
            store: &flush.window_store,
            logs: &flush.window_logs,
            clock: &*flush.daily.clock,
        },
        // the six queues every pod publishes to the Redis buffer; the daily tag queue has its own job
        published: SpendUpdateQueues {
            entity: &runtime.entity,
            daily_user: &runtime.daily.user,
            daily_team: &runtime.daily.team,
            daily_org: &runtime.daily.org,
            daily_end_user: &runtime.daily.end_user,
            daily_agent: &runtime.daily.agent,
            window: Some(runtime.window.as_ref()),
        },
    };
    match buffer {
        SpendBuffer::Redis => commit_redis_spend(runtime, flush, &writers, retries).await,
        SpendBuffer::Memory => commit_memory_spend(runtime, flush, &writers, retries)
            .await
            .map_err(SpendFlushError::Memory),
    }
}

// _commit_spend_updates_to_db_without_redis_buffer over the runtime's entity, five daily, window and discovery queues.
async fn commit_memory_spend(
    runtime: &SpendRuntime,
    flush: &SpendFlushParts,
    writers: &PassWriters<'_>,
    retries: u32,
) -> Result<(), Box<MemoryFlushError<EntityTableError, ResetCacheError>>> {
    // the tool policy routes bound the same upsert with the same deadline
    let discovery = PostgresToolDiscovery {
        store: PostgresStore::clone(&flush.store),
        ids: &UuidToolIdGenerator,
        bounds: StatementBounds {
            deadline: STATEMENT_DEADLINE,
            canceller: &*flush.canceller,
        },
        clock: &*flush.daily.clock,
    };
    // both shutdown paths cancel runtime.shutdown_signal before the last flush, and a cancelled token hands every daily commit back unwritten
    let shutdown = CancellationToken::new();
    let daily = DailySpendQueues {
        user: &runtime.daily.user,
        team: &runtime.daily.team,
        org: &runtime.daily.org,
        end_user: &runtime.daily.end_user,
        agent: &runtime.daily.agent,
    };
    let pass = MemorySpendFlush {
        entity_queue: &runtime.entity,
        entity_writer: &writers.entity,
        entity_cache: &writers.cache,
        policy: writers.policy,
        daily,
        daily_commits: &runtime.tasks,
        daily_parts: &flush.daily,
        window_queue: &runtime.window,
        window: &writers.window,
        discovery_queue: &runtime.discovery,
        discovery: &discovery,
        shutdown: &shutdown,
    };
    pass.commit_spend_updates(retries).await.map_err(Box::new)
}

// _commit_spend_updates_to_db_with_redis: every pod publishes, and only the db_spend_update_job lease holder commits.
async fn commit_redis_spend(
    runtime: &SpendRuntime,
    flush: &SpendFlushParts,
    writers: &PassWriters<'_>,
    retries: u32,
) -> Result<(), SpendFlushError> {
    RedisSpendFlush {
        queues: writers.published,
        publisher: &runtime.publisher,
        buffer: &runtime.redis_buffer,
        lease: &*runtime.leases,
        entity_writer: &writers.entity,
        entity_cache: &writers.cache,
        policy: writers.policy,
        daily_parts: &flush.daily,
        window: &writers.window,
    }
    .commit_spend_updates(retries)
    .await
    .map_err(|error| SpendFlushError::Redis(Box::new(error)))
}

// The scheduler and the shutdown flush take this before the runtime exists, so it reads Started.spend_runtime's slot on every call.
pub struct RuntimeSpendPass {
    pub runtime: Arc<OnceLock<Arc<SpendRuntime>>>,
    pub buffer: SpendBuffer,
}

impl SpendFlushPassPort for RuntimeSpendPass {
    fn commit_spend_updates(&self, retries: u32) -> BoxFuture<'_, Result<(), JobBodyError>> {
        Box::pin(async move {
            // LiteLLM neither schedules update_spend nor flushes at shutdown without a prisma client
            let Some(runtime) = self.runtime.get() else {
                return Ok(());
            };
            let attached = runtime
                .flush
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            let Some(flush) = attached else {
                return Ok(());
            };
            commit_spend(runtime, &flush, self.buffer, retries)
                .await
                .map_err(JobBodyError::SpendFlush)
        })
    }
}
