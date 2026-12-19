#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_db::autorouter_turn_sql::transaction::{
    AutoRouterTurnTransaction, TurnFlag, TurnTime,
};
use betterlite_db::baseline::records::decode_baseline_record;
use betterlite_db::model_usage::{ModelUsageKey, ModelUsageTransaction};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::redis_spend::log_row::{SpendLogRow, SpendLogValue};
use betterlite_db::shadow_tables::rows::FunnelStage;
use betterlite_db::spend_flush::service::{ServiceFuture, SpendLogsService};
use betterlite_db::spend_log_storage::rows::QueuePosition;
use betterlite_db::spend_log_storage::rows::parking::requeue_spend_logs;
use betterlite_db::spend_queues::entity::SpendAmount;
use betterlite_models::tool_spend::ToolUsageTransaction;
use betterlite_redis_fixture::server::RedisFixture;
use betterlite_server::spend::runtime::{SpendRuntime, SpendRuntimeSlot};
use chrono::{DateTime, TimeZone as _, Utc};
use rust_decimal::Decimal;
use tokio::time::timeout;

use super::RuntimeSpendLogs;
use crate::background_jobs::adapters::spend_flush::tests::support::{
    Database, RecordingFailures, flush_parts, redis_cache, spend_runtime,
};
use crate::background_jobs::bodies::error::JobBodyError;
use crate::background_jobs::bodies::ports::SpendLogsPort as _;

const BLOCKED: Duration = Duration::from_millis(200);
const SETTLED: Duration = Duration::from_secs(10);

const LOGGED_SQL: &str = r#"SELECT request_id FROM "LiteLLM_SpendLogs""#;
const GUARDRAIL_INDEX_SQL: &str =
    r#"SELECT guardrail_id FROM "LiteLLM_SpendLogGuardrailIndex" WHERE request_id = 'req-1'"#;
const GUARDRAIL_METRICS_SQL: &str = r#"SELECT requests_evaluated::text FROM "LiteLLM_DailyGuardrailMetrics" WHERE guardrail_id = 'g1' AND date = '2026-01-02'"#;
const TOOL_INDEX_SQL: &str =
    r#"SELECT tool_name FROM "LiteLLM_SpendLogToolIndex" WHERE request_id = 'req-1'"#;
const TOOL_ROLLUP_SQL: &str =
    r#"SELECT request_count::text FROM "LiteLLM_DailyToolSpend" WHERE tool_name = 'search'"#;
const MODEL_ROLLUP_SQL: &str =
    r#"SELECT request_count::text FROM "LiteLLM_DailyModelUsage" WHERE model = 'gpt-4o'"#;
const TURN_ROLLUP_SQL: &str =
    r#"SELECT turns::text FROM "LiteLLM_AutoRouterSession" WHERE api_key = 'sk-1'"#;

// One canonical baseline record B1699 stores, so the census sees one baseline entry.
const BASELINE_RECORD: &str = r#"{"scope":"autorouter-baseline:v3:0000000000000000000000000000000000000000000000000000000000000000","api_key":"sk-1","session_id":"sess-1","router_name":"auto-router","baseline_model":"anthropic/claude-opus-5","observation":{"request_id":"req-template","started_at":1.5,"available_at":2.0,"outcome":"complete","baseline_equivalent":true},"pricing":{"model":"m","provider":"anthropic","prices":null,"basis":[null,null,null],"actual_spend":0.5,"classifier_cost":0.0},"turn":null,"daily":null}"#;

// The drain takes a SpendLogsService, the shape ProductionShutdown hands it this port in.
struct PortService<'port>(&'port RuntimeSpendLogs);

impl SpendLogsService for PortService<'_> {
    type Error = JobBodyError;

    fn recover_parked_logs(&self) -> ServiceFuture<'_, usize> {
        self.0.recover_parked_logs()
    }

    fn queued_transactions(&self) -> i64 {
        self.0.queued_transactions()
    }

    fn update_spend_logs(&self) -> ServiceFuture<'_, Result<(), JobBodyError>> {
        self.0.update_spend_logs()
    }

    fn run_spend_logs(&self) -> ServiceFuture<'_, Result<(), JobBodyError>> {
        self.0.run_spend_logs()
    }
}

// A runtime with its parts attached over the case's database, read through the port's slot.
struct Case {
    database: Database,
    runtime: Arc<SpendRuntime>,
    failures: Arc<RecordingFailures>,
    port: RuntimeSpendLogs,
}

impl Case {
    async fn attached() -> Self {
        let database = Database::open().await;
        let runtime = spend_runtime(None);
        let failures = Arc::new(RecordingFailures::default());
        runtime
            .attach_flush(flush_parts(
                &database.store,
                Arc::<RecordingFailures>::clone(&failures),
            ))
            .unwrap();
        let port = installed(&runtime);
        Self {
            database,
            runtime,
            failures,
            port,
        }
    }

    fn enqueue(&self, request_id: &str) {
        self.runtime
            .logs
            .enqueue(&[spend_log_row(request_id)], QueuePosition::Tail);
    }

    async fn logged(&self) -> Option<String> {
        self.database.text(LOGGED_SQL).await
    }
}

fn installed(runtime: &Arc<SpendRuntime>) -> RuntimeSpendLogs {
    let slot = SpendRuntimeSlot::default();
    let stored = slot.get_or_init(|| Arc::clone(runtime));
    assert!(Arc::ptr_eq(stored, runtime));
    RuntimeSpendLogs { runtime: slot }
}

// Parts over a store with no pool: the census and the recovery never open a session.
fn attach_without_database(runtime: &SpendRuntime) {
    let store = Arc::new(PostgresStore { pool: None });
    runtime
        .attach_flush(flush_parts(&store, Arc::new(RecordingFailures::default())))
        .unwrap();
}

async fn assert_answers_empty(port: &RuntimeSpendLogs) {
    assert_eq!(port.recover_parked_logs().await, 0);
    assert_eq!(port.queued_transactions(), 0);
    port.update_spend_logs().await.unwrap();
    port.run_spend_logs().await.unwrap();
}

fn text(value: &str) -> SpendLogValue {
    SpendLogValue::Text(value.to_owned())
}

fn guardrail_metadata() -> SpendLogValue {
    let entry = BTreeMap::from([
        ("guardrail_id".to_owned(), text("g1")),
        ("guardrail_status".to_owned(), text("success")),
    ]);
    SpendLogValue::Object(BTreeMap::from([(
        "guardrail_information".to_owned(),
        SpendLogValue::Array(vec![SpendLogValue::Object(entry)]),
    )]))
}

// A spend log row the table takes and the guardrail usage tracker reads one passed guardrail from.
fn spend_log_row(request_id: &str) -> SpendLogRow {
    BTreeMap::from([
        ("request_id".to_owned(), text(request_id)),
        ("call_type".to_owned(), text("acompletion")),
        ("status".to_owned(), text("success")),
        ("api_key".to_owned(), text("sk-1")),
        ("team_id".to_owned(), text("team-1")),
        (
            "spend".to_owned(),
            SpendLogValue::Decimal(Decimal::new(25, 2)),
        ),
        ("startTime".to_owned(), text("2026-01-02T03:04:05")),
        ("endTime".to_owned(), text("2026-01-02T03:04:06")),
        ("model".to_owned(), text("gpt-4o")),
        ("metadata".to_owned(), guardrail_metadata()),
    ])
}

fn started() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap()
}

fn tool_transaction() -> ToolUsageTransaction {
    ToolUsageTransaction {
        request_id: "req-1".to_owned(),
        date: "2026-01-02".to_owned(),
        start_time: started(),
        tool_names: vec!["search".to_owned()],
        spend: Decimal::new(25, 2),
        total_tokens: 10,
    }
}

fn model_transaction() -> ModelUsageTransaction {
    ModelUsageTransaction {
        key: ModelUsageKey {
            date: "2026-01-02".to_owned(),
            model_group: "gpt-4o".to_owned(),
            model: "gpt-4o".to_owned(),
            custom_llm_provider: "openai".to_owned(),
            task_type: "uncategorized".to_owned(),
        },
        spend: SpendAmount(Decimal::new(25, 2)),
        prompt_tokens: 3,
        completion_tokens: 4,
        successful: true,
    }
}

fn turn_transaction() -> AutoRouterTurnTransaction {
    AutoRouterTurnTransaction {
        api_key: "sk-1".to_owned(),
        session_id: "sess-1".to_owned(),
        router_name: "auto-router".to_owned(),
        router_type: "simple-shuffle".to_owned(),
        model: "gpt-4o".to_owned(),
        turn_at: TurnTime::Aware(started().fixed_offset()),
        total_tokens: 7,
        spend: Decimal::new(25, 2),
        saved_spend: Decimal::ZERO,
        classifier_cost: Decimal::ZERO,
        covered: TurnFlag(false),
        cache_hit: TurnFlag(false),
        cache_ttl_seconds: None,
        cache_touched: TurnFlag(false),
        tier: None,
        baseline_model: None,
        savings_estimated_turns: 0,
        savings_estimated_actual_spend: Decimal::ZERO,
        savings_estimated_saved_spend: Decimal::ZERO,
        user_id: "u1".to_owned(),
    }
}

#[tokio::test]
async fn spend_logs_port_writes_the_logs_and_every_stage() {
    let case = Case::attached().await;
    case.enqueue("req-1");
    let usage = &case.runtime.usage;
    usage.tool_usage.push(tool_transaction()).await.unwrap();
    usage.model_usage.push(model_transaction()).await.unwrap();
    usage.turns.push(turn_transaction()).await.unwrap();
    case.port.run_spend_logs().await.unwrap();
    let database = &case.database;
    assert_eq!(case.logged().await.as_deref(), Some("req-1"));
    assert_eq!(
        database.text(GUARDRAIL_INDEX_SQL).await.as_deref(),
        Some("g1")
    );
    assert_eq!(
        database.text(GUARDRAIL_METRICS_SQL).await.as_deref(),
        Some("1")
    );
    assert_eq!(
        database.text(TOOL_INDEX_SQL).await.as_deref(),
        Some("search")
    );
    assert_eq!(database.text(TOOL_ROLLUP_SQL).await.as_deref(), Some("1"));
    assert_eq!(database.text(MODEL_ROLLUP_SQL).await.as_deref(), Some("1"));
    assert_eq!(database.text(TURN_ROLLUP_SQL).await.as_deref(), Some("1"));
    assert_eq!(case.port.queued_transactions(), 0);
    assert!(case.failures.events().is_empty());
    case.database.close().await;
}

#[tokio::test]
async fn spend_logs_port_drains_after_the_signal_is_cancelled() {
    let case = Case::attached().await;
    case.enqueue("req-1");
    case.runtime.shutdown_signal.cancel();
    case.runtime
        .shutdown(&PortService(&case.port))
        .await
        .unwrap();
    assert_eq!(case.logged().await.as_deref(), Some("req-1"));
    assert!(case.runtime.logs.is_empty());
    case.database.close().await;
}

#[tokio::test]
async fn spend_logs_port_guarded_pass_flushes_baseline_only_when_empty() {
    let case = Case::attached().await;
    let held = case.runtime.write_lock.lock().await;
    timeout(SETTLED, case.port.update_spend_logs())
        .await
        .unwrap()
        .unwrap();
    drop(held);
    assert_eq!(case.logged().await, None);
    case.database.close().await;
}

#[tokio::test]
async fn spend_logs_port_guarded_pass_waits_for_the_runtime_write_lock() {
    let case = Case::attached().await;
    case.enqueue("req-1");
    let held = case.runtime.write_lock.lock().await;
    assert!(
        timeout(BLOCKED, case.port.update_spend_logs())
            .await
            .is_err()
    );
    assert_eq!(case.runtime.logs.len(), 1);
    timeout(SETTLED, case.port.run_spend_logs())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(case.logged().await.as_deref(), Some("req-1"));
    drop(held);
    case.enqueue("req-2");
    case.port.update_spend_logs().await.unwrap();
    assert!(case.runtime.logs.is_empty());
    case.database.close().await;
}

#[tokio::test]
async fn spend_logs_port_counts_every_queue() {
    let runtime = spend_runtime(None);
    attach_without_database(&runtime);
    let port = installed(&runtime);
    assert_eq!(port.queued_transactions(), 0);
    runtime
        .logs
        .enqueue(&[spend_log_row("req-1")], QueuePosition::Tail);
    let usage = &runtime.usage;
    usage.tool_usage.push(tool_transaction()).await.unwrap();
    usage.model_usage.push(model_transaction()).await.unwrap();
    usage.turns.push(turn_transaction()).await.unwrap();
    let record = decode_baseline_record(BASELINE_RECORD.as_bytes()).unwrap();
    usage.baseline.push(record).await.unwrap();
    usage.funnel.record("job-1", FunnelStage::Shed);
    assert_eq!(port.queued_transactions(), 6);
}

#[tokio::test]
async fn spend_logs_port_recovers_parked_rows() {
    let redis = RedisFixture::start().await.unwrap();
    let runtime = spend_runtime(Some(redis_cache(&redis).await));
    attach_without_database(&runtime);
    requeue_spend_logs(
        &runtime.logs,
        &runtime.redis_buffer,
        &[spend_log_row("req-1")],
    )
    .await;
    assert!(runtime.logs.is_empty());
    let port = installed(&runtime);
    assert_eq!(port.recover_parked_logs().await, 1);
    assert_eq!(runtime.logs.len(), 1);
}

#[tokio::test]
async fn spend_logs_port_answers_empty_without_a_runtime() {
    let runtime = spend_runtime(None);
    runtime
        .logs
        .enqueue(&[spend_log_row("req-1")], QueuePosition::Tail);
    let port = RuntimeSpendLogs {
        runtime: SpendRuntimeSlot::default(),
    };
    assert_answers_empty(&port).await;
    assert_eq!(runtime.logs.len(), 1);
}

#[tokio::test]
async fn spend_logs_port_answers_empty_without_flush_parts() {
    let runtime = spend_runtime(None);
    runtime
        .logs
        .enqueue(&[spend_log_row("req-1")], QueuePosition::Tail);
    let port = installed(&runtime);
    assert_answers_empty(&port).await;
    assert_eq!(runtime.logs.len(), 1);
}
