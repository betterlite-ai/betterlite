use std::convert::Infallible;
use std::sync::{Arc, PoisonError};

use betterlite_db::autorouter_drain::{AutoRouterDrain, PostgresTurns};
use betterlite_db::baseline::publication::pricing::PublicationPricing;
use betterlite_db::baseline::store::{BaselineAccounting, BaselineAccountingStore};
use betterlite_db::database_replica::pinned::WriterPinnedClient;
use betterlite_db::guardrail_usage_rollups::postgres::PostgresGuardrailRollups;
use betterlite_db::model_usage::writer::PostgresModelUsageWriter;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::request_usage::flush::{
    GuardrailStage, ModelUsageDrain, RequestUsageQueues, SpendLogsJob, SpendLogsJobError,
    ToolUsageDrain, queued_spend_transactions,
};
use betterlite_db::spend_log_storage::postgres::{PostgresSpendLogsWriter, SpendLogStoreError};
use betterlite_db::spend_log_storage::rows::parking::recover_parked_spend_logs;
use betterlite_db::spend_log_storage::rows::writer::{
    DEFAULT_RETRIES as LOG_RETRIES, FlushPolicy, NoExternalSpendWriter, SpendLogFailureSink,
    SpendLogFlush,
};
use betterlite_db::tool_spend::writer::PostgresToolSpendWriter;
use betterlite_db::tool_spend::{DEFAULT_RETRIES as TOOL_RETRIES, FlushPolicy as ToolFlushPolicy};
use betterlite_server::spend::runtime::parts::SpendFlushParts;
use betterlite_server::spend::runtime::pricing::PricingView;
use betterlite_server::spend::runtime::{SpendRuntime, SpendRuntimeSlot};
use betterlite_server::spend::startup::shadow::StoreShadowTables;
use chrono::Utc;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::background_jobs::bodies::error::JobBodyError;
use crate::background_jobs::bodies::ports::SpendLogsPort;
use crate::job_scheduler::BoxFuture;

pub(crate) mod tests;

// update_spend_logs_job's census-gated pass under the write lock, or the drain's _run_spend_logs_job
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SpendLogsPass {
    Guarded,
    Unguarded,
}

// The production writers one pass writes through, each over its own handle on the attached store.
struct PassWriters {
    logs: PostgresSpendLogsWriter,
    guardrails: PostgresGuardrailRollups,
    tools: PostgresToolSpendWriter,
    models: PostgresModelUsageWriter,
    turns: PostgresTurns,
    accounting: PostgresStore,
    shadows: StoreShadowTables,
}

// The stages the job runs over the attached retry recipe, with the baseline store run_pass built.
struct PassStages<'run, Accounting> {
    logs: SpendLogFlush<
        'run,
        PostgresSpendLogsWriter,
        NoExternalSpendWriter,
        dyn SpendLogFailureSink,
    >,
    tools: ToolUsageDrain<'run, PostgresToolSpendWriter>,
    models: ModelUsageDrain<'run, PostgresModelUsageWriter>,
    accounting: &'run Accounting,
}

type PassError = SpendLogsJobError<SpendLogStoreError, Infallible>;

// The job bodies and the shutdown take this before the runtime exists, so every call reads Started.spend_runtime's slot.
pub struct RuntimeSpendLogs {
    pub runtime: SpendRuntimeSlot,
}

impl RuntimeSpendLogs {
    // LiteLLM's drain returns without a prisma client, so no runtime or no attached database answers as an empty queue
    fn attached(&self) -> Option<(&SpendRuntime, Arc<SpendFlushParts>)> {
        let runtime = self.runtime.get()?.as_ref();
        let flush = runtime
            .flush
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()?;
        Some((runtime, flush))
    }

    fn pass(&self, pass: SpendLogsPass) -> BoxFuture<'_, Result<(), JobBodyError>> {
        let attached = self.attached();
        Box::pin(async move {
            let Some((runtime, flush)) = attached else {
                return Ok(());
            };
            run_pass(runtime, &flush, pass)
                .await
                .map_err(|error| match error {
                    SpendLogsJobError::Logs(source) => JobBodyError::SpendLogs(source),
                    SpendLogsJobError::Cancelled => JobBodyError::Cancelled,
                })
        })
    }
}

impl SpendLogsPort for RuntimeSpendLogs {
    fn recover_parked_logs(&self) -> BoxFuture<'_, usize> {
        let attached = self.attached();
        Box::pin(async move {
            let Some((runtime, _flush)) = attached else {
                return 0;
            };
            recover_parked_spend_logs(&runtime.logs, &runtime.redis_buffer).await
        })
    }

    fn queued_transactions(&self) -> i64 {
        let Some((runtime, _flush)) = self.attached() else {
            return 0;
        };
        queued_spend_transactions(&request_queues(runtime))
    }

    fn update_spend_logs(&self) -> BoxFuture<'_, Result<(), JobBodyError>> {
        self.pass(SpendLogsPass::Guarded)
    }

    fn run_spend_logs(&self) -> BoxFuture<'_, Result<(), JobBodyError>> {
        self.pass(SpendLogsPass::Unguarded)
    }
}

// _total_queued_spend_transactions and the job read the same six queues the runtime built once.
fn request_queues(runtime: &SpendRuntime) -> RequestUsageQueues<'_> {
    RequestUsageQueues {
        logs: &runtime.logs,
        tool_usage: &runtime.usage.tool_usage,
        model_usage: &runtime.usage.model_usage,
        turns: &runtime.usage.turns,
        baseline: &runtime.usage.baseline,
        funnel: &runtime.usage.funnel,
    }
}

// One pass over writers built for it; the database never sees an external post, since db_writer_client is never assigned.
async fn run_pass(
    runtime: &SpendRuntime,
    flush: &SpendFlushParts,
    pass: SpendLogsPass,
) -> Result<(), PassError> {
    let writers = PassWriters {
        logs: PostgresSpendLogsWriter {
            store: PostgresStore::clone(&flush.store),
        },
        guardrails: PostgresGuardrailRollups {
            store: PostgresStore::clone(&flush.store),
        },
        tools: PostgresToolSpendWriter {
            store: PostgresStore::clone(&flush.store),
        },
        models: PostgresModelUsageWriter {
            store: PostgresStore::clone(&flush.store),
        },
        turns: PostgresTurns {
            store: PostgresStore::clone(&flush.store),
        },
        accounting: PostgresStore::clone(&flush.store),
        shadows: StoreShadowTables {
            store: Arc::clone(&flush.store),
        },
    };
    let pricing = PricingView(runtime.pricing.as_ref());
    let accounting = BaselineAccountingStore {
        database: WriterPinnedClient::Writer(&writers.accounting),
        pricing: PublicationPricing {
            context: &pricing,
            database: runtime.pricing.zone().clone(),
            moment: Utc::now(),
        },
        generate_id: Uuid::new_v4,
    };
    stage_pass(runtime, flush, &writers, &accounting, pass).await
}

// The log write retries as update_spend_logs does, and the tool and model drains share tool_spend's retries.
async fn stage_pass<Accounting>(
    runtime: &SpendRuntime,
    flush: &SpendFlushParts,
    writers: &PassWriters,
    accounting: &Accounting,
    pass: SpendLogsPass,
) -> Result<(), PassError>
where
    Accounting: BaselineAccounting,
{
    let limits = runtime.settings.statement_limits;
    let pause = &*flush.daily.pause;
    let jitter = &*flush.daily.jitter;
    let stages = PassStages {
        logs: SpendLogFlush {
            writer: &writers.logs,
            external: None,
            queue: &runtime.logs,
            redis: &runtime.redis_buffer,
            failures: flush.daily.failures.as_ref(),
            pause,
            clock: &*flush.daily.clock,
            policy: FlushPolicy {
                retries: LOG_RETRIES,
                limits,
                spend_logs_url: runtime.settings.spend_logs_url.clone(),
            },
        },
        tools: ToolUsageDrain {
            writer: &writers.tools,
            policy: ToolFlushPolicy {
                limits,
                retries: TOOL_RETRIES,
            },
            jitter,
            pause,
        },
        models: ModelUsageDrain {
            writer: &writers.models,
            retries: TOOL_RETRIES,
            jitter,
            pause,
        },
        accounting,
    };
    stages.run(runtime, writers, pass).await
}

impl<Accounting> PassStages<'_, Accounting>
where
    Accounting: BaselineAccounting,
{
    async fn run(
        self,
        runtime: &SpendRuntime,
        writers: &PassWriters,
        pass: SpendLogsPass,
    ) -> Result<(), PassError> {
        let Self {
            logs,
            tools,
            models,
            accounting,
        } = self;
        let guardrails = GuardrailStage {
            pending: &runtime.usage.guardrail_rollups,
            sink: &writers.guardrails,
            limits: runtime.settings.statement_limits,
            pause: logs.pause,
        };
        let turns = AutoRouterDrain::new(&writers.turns, tools.jitter, tools.pause);
        // request_spend_log_flush reaches the monitor while one runs, and with none it reaches nothing, so the pass wakes a signal of its own
        let own_signal = Notify::new();
        let installed = runtime.logs.flush_signal();
        // both shutdown paths cancel runtime.shutdown_signal before the drain's passes, and that token would requeue every drained batch
        let shutdown = CancellationToken::new();
        let job = SpendLogsJob {
            queues: request_queues(runtime),
            logs,
            guardrails,
            tools,
            models,
            turns,
            accounting,
            notifier: installed.as_deref().unwrap_or(&own_signal),
            shadows: &writers.shadows,
            write_lock: &runtime.write_lock,
            shutdown: &shutdown,
        };
        match pass {
            SpendLogsPass::Guarded => job.update_spend_logs_job().await,
            SpendLogsPass::Unguarded => job.run_spend_logs_job().await,
        }
    }
}
