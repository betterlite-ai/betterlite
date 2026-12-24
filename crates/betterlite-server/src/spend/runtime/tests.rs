#![cfg(test)]

use std::collections::BTreeMap;
use std::ptr::{self, addr_eq};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

use betterlite_auth::auth_cache::gateway_cache;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::disk::Clock;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_config::collector::TracebackPolicy;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::spend_queue::SpendQueueSettings;
use betterlite_config::spend_storage::load_spend_storage_policy;
use betterlite_config::types::ProxyTrust;
use betterlite_db::daily_records::projection::DailyPricing;
use betterlite_db::daily_spend_sql::values::SpendColumnValue;
use betterlite_db::key_user_writes::retry::SystemWriteClock;
use betterlite_db::migration_ledger::lock::SystemJitter;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::redis_spend::codec::decode_log_record;
use betterlite_db::redis_spend::events::NoRedisBufferEventSink;
use betterlite_db::redis_spend::log_row::SpendLogRow;
use betterlite_db::request_usage::flush::{RequestUsageQueues, queued_spend_transactions};
use betterlite_db::request_usage::queues::UsageQueue;
use betterlite_db::spend_batches::StatementLimits;
use betterlite_db::spend_commit::daily::postgres::PostgresDailyChunks;
use betterlite_db::spend_flush::daily::DailyCommitParts;
use betterlite_db::spend_flush::monitor::SpendMonitorSettings;
use betterlite_db::spend_flush::shutdown::MonitorStartError;
use betterlite_db::spend_log_storage::postgres::PostgresSpendLogsWriter;
use betterlite_db::spend_log_storage::rows::writer::NoSpendLogFailureSink;
use betterlite_db::spend_queues::daily::DailySpendUpdateQueue;
use betterlite_db::spend_queues::entity::SpendAmount;
use betterlite_db::spend_writer::SpendWriterOperation;
use betterlite_db::spend_writer::accounting::{
    SpendAccounting, SpendAccountingAdmission as _, SpendAccountingClosed,
    SpendAccountingEnvironment, batch_database_updates,
};
use betterlite_db::spend_writer::settings::SpendWriterSettings;
use betterlite_db::tool_policy_store::deadline::TlsCanceller;
use betterlite_db::tool_spend::TokioPause;
use betterlite_db::window_spend::sql::SqlWindowSpendLogs;
use betterlite_db::window_spend::store::WindowSpendStore;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::end_user::EndUserCostTrackingSettings;
use betterlite_logging::payload::deps::SystemPayloadClock;
use betterlite_logging::spend_bodies::SpendStoragePolicy;
use betterlite_logging::spend_bodies::session::SpendTimestamp;
use betterlite_logging::spend_sanitize::SpendSanitizePolicy;
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::savings_pricing::context::{ModelIdentity, SavingsPricingContext as _};
use betterlite_models::source::CatalogStore;
use betterlite_models::tool_spend::ToolUsageTransaction;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;
use chrono::{NaiveDateTime, Utc};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use jiff::tz::TimeZoneDatabase;
use rstest::rstest;
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::watch;
use tokio_postgres::NoTls;

use super::parts::{SpendFlushParts, SpendRuntimeParts};
use super::pricing::{PricingView, SpendPricingSource};
use super::{SpendRuntime, SpendRuntimeError, SpendRuntimeSettings};
use crate::cost_estimate_route::testing::service_from;
use crate::server::shared_state::shared;
use crate::spend::callbacks::ports::{CallbackSpend, CallbackSpendWrite as _};
use crate::spend::callbacks::response::classify;
use crate::spend::callbacks::settle::invoked_realtime_names;
use crate::spend::callbacks::write::RuntimeCallbackSpendWrite;
use crate::spend::payload::SpendPayloadSettings;
use crate::state::cost_service::{CostInputs, build_cost_service};
use crate::state::spend_runtime::Slot;

pub(crate) mod support;

use self::support::{FakeSpendLogs, StaticPayload};

const PAYLOAD: &str = r#"{"user":"u1","api_key":"k1","model":"gpt-4o","model_group":"gpt-4o","custom_llm_provider":"openai","prompt_tokens":3,"completion_tokens":4,"total_tokens":7,"request_id":"req-b070","startTime":"2025-01-02T03:04:05Z","endTime":"2025-01-02T03:04:06Z","request_tags":"[]","metadata":"{}","status":"success","spend":0.25}"#;
const ACCOUNTING_ROW: &str = r#"{"user":"u1","api_key":"k1","model":"gpt-4o","model_group":"gpt-4o","custom_llm_provider":"openai","call_type":"acompletion","prompt_tokens":3,"completion_tokens":4,"request_id":"req-b070-accounting","startTime":"2025-01-02T03:04:05Z","endTime":"2025-01-02T03:04:06Z","request_tags":"[\"tag-a\",\"tag-b\"]","metadata":"{}","status":"success","spend":0.25,"team_id":"team-1","organization_id":"org-1","end_user":"eu-1","agent_id":"agent-1"}"#;
const CONFIG: &str = "model_list:
  - {model_name: b070-spend, litellm_params: {model: openai/gpt-4o}}
";
const POLICY: &str = "general_settings:
  disable_spend_updates: true
  disable_spend_logs: null
litellm_settings:
  max_budget: 25.5
";
// The columns the spend log insert writes, with the claim's unique key.
const SPEND_LOGS_SCHEMA: &str = r#"
CREATE TABLE "LiteLLM_SpendLogs" (
    request_id TEXT PRIMARY KEY,
    call_type TEXT,
    api_key TEXT,
    spend DOUBLE PRECISION,
    total_tokens INTEGER,
    prompt_tokens INTEGER,
    completion_tokens INTEGER,
    "startTime" TIMESTAMP(3),
    "endTime" TIMESTAMP(3),
    "completionStartTime" TIMESTAMP(3),
    model TEXT,
    model_id TEXT,
    model_group TEXT,
    custom_llm_provider TEXT,
    api_base TEXT,
    "user" TEXT,
    metadata JSONB,
    cache_hit TEXT,
    cache_key TEXT,
    request_tags JSONB,
    team_id TEXT,
    organization_id TEXT,
    end_user TEXT,
    requester_ip_address TEXT,
    messages JSONB,
    response JSONB,
    agent_id TEXT,
    request_duration_ms INTEGER,
    status TEXT,
    mcp_namespaced_tool_name TEXT,
    proxy_server_request JSONB,
    session_id TEXT,
    litellm_call_id TEXT,
    billing_agent_id TEXT
)
"#;

fn settings() -> SpendRuntimeSettings {
    SpendRuntimeSettings {
        writer: SpendWriterSettings::default(),
        queue: SpendQueueSettings {
            queue_capacity: 64,
            aggregation_threshold: 32,
            flush_count: 8,
            default_lock_ttl_seconds: 60,
        },
        monitor: SpendMonitorSettings::DEFAULT,
        log_queue_bytes: 4096,
        accounting_capacity: 8,
        use_redis_transaction_buffer: false,
        dequeue_count: 100,
        statement_limits: StatementLimits {
            max_bytes: 2_000_000,
            max_rows: 100,
        },
        spend_logs_url: None,
    }
}

// Parts with a spend logs table over no pool: the usage queues reach the writers, and nothing opens a connection.
fn logged_parts(pricing: Arc<dyn SpendPricingSource>) -> SpendRuntimeParts {
    let mut parts = support::parts_with(pricing);
    parts.spend_logs = Some(Arc::new(PostgresSpendLogsWriter {
        store: PostgresStore { pool: None },
    }));
    parts
}

fn service() -> FakeSpendLogs {
    FakeSpendLogs {
        queued: AtomicI64::new(0),
        runs: AtomicUsize::new(0),
    }
}

#[derive(Parser)]
struct DatabaseEnvironment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn spend_logs_store() -> (PostgresFixture, PostgresStore) {
    let url = DatabaseEnvironment::parse_from(["spend-runtime-tests"])
        .url
        .map(SecretString::from);
    let fixture = PostgresFixture::provision_with_statements(
        url.as_ref(),
        vec![SPEND_LOGS_SCHEMA.to_owned()],
    )
    .resolve()
    .await
    .unwrap();
    let manager = Manager::new(fixture.options.url.expose_secret().parse().unwrap(), NoTls);
    let pool = Pool::builder(manager).max_size(1).build().unwrap();
    (fixture, PostgresStore { pool: Some(pool) })
}

async fn daily_len(queue: &DailySpendUpdateQueue) -> usize {
    queue
        .flush_aggregated_daily_rows()
        .await
        .expect("the daily queue flushes")
        .len()
}

fn accounting_row() -> SpendLogRow {
    decode_log_record(ACCOUNTING_ROW.as_bytes())
        .expect("the accounting row decodes")
        .expect("the accounting row is a JSON object")
}

fn accounting_work() -> SpendAccounting {
    SpendAccounting {
        response_cost: Some(SpendAmount(Decimal::new(25, 2))),
        user_id: Some("u1".to_owned()),
        hashed_token: Some("hash-1".to_owned()),
        team_id: Some("team-1".to_owned()),
        org_id: Some("org-1".to_owned()),
        project_id: Some("proj-1".to_owned()),
        end_user_id: Some("eu-1".to_owned()),
        model_access_groups: vec!["g1".to_owned(), "g2".to_owned()],
        payload: accounting_row(),
    }
}

#[tokio::test]
async fn drains_the_admitted_accounting_before_the_shutdown_returns() {
    let (failures, sink) = support::recording_failures();
    let mut parts = logged_parts(support::pricing());
    parts.failures = sink;
    let runtime = SpendRuntime::new(settings(), parts).expect("the runtime");
    let request = support::request();
    let payload = StaticPayload(PAYLOAD);
    assert!(runtime.writer().update_database(&payload, &request).await);
    assert!(runtime.writer().update_database(&payload, &request).await);
    assert!(runtime.writer().update_database(&payload, &request).await);

    let logging = service();
    runtime
        .shutdown(&logging)
        .await
        .expect("the shutdown drains the accounting worker");

    assert_eq!(runtime.usage.model_usage.len(), 3);
    assert_eq!(logging.runs.load(Ordering::SeqCst), 0);
    let charged = runtime
        .entity
        .flush_aggregated_transactions()
        .expect("the entity queue flushes");
    assert_eq!(
        charged.user_list_transactions.get("u1"),
        Some(&SpendAmount(Decimal::new(75, 2)))
    );
    assert_eq!(charged.key_list_transactions.len(), 1);
    assert!(failures.reported.lock().unwrap().is_empty());
}

#[tokio::test]
async fn acknowledges_an_admission_closed_by_the_shutdown_and_reports_it() {
    let pricing = support::pricing();
    let (failures, sink) = support::recording_failures();
    let mut parts = support::parts_with(Arc::clone(&pricing));
    parts.failures = sink;
    let runtime = SpendRuntime::new(settings(), parts).expect("the runtime");
    let logging = service();
    runtime.shutdown(&logging).await.expect("the shutdown");

    let refused = SpendAccounting {
        response_cost: None,
        user_id: None,
        hashed_token: None,
        team_id: None,
        org_id: None,
        project_id: None,
        end_user_id: None,
        model_access_groups: Vec::new(),
        payload: SpendLogRow::new(),
    };
    assert!(matches!(
        runtime.admit(refused).await,
        Err(SpendAccountingClosed)
    ));

    let request = support::request();
    let payload = StaticPayload(PAYLOAD);
    assert!(runtime.writer().update_database(&payload, &request).await);
    assert_eq!(
        *failures.reported.lock().unwrap(),
        vec![SpendWriterOperation::UpdateDatabase]
    );
}

#[tokio::test]
async fn starts_one_monitor_and_the_shutdown_stops_it() {
    let runtime = SpendRuntime::new(settings(), support::parts_with(support::pricing()))
        .expect("the runtime");
    let monitor_settings = settings().monitor;
    let first = Arc::new(service());
    runtime
        .monitor
        .start(
            Arc::clone(&first),
            Arc::clone(&runtime.logs),
            monitor_settings,
        )
        .expect("the first monitor starts");
    let second = Arc::new(service());
    assert!(matches!(
        runtime
            .monitor
            .start(second, Arc::clone(&runtime.logs), monitor_settings),
        Err(MonitorStartError::AlreadyRunning)
    ));
    assert!(runtime.monitor.is_running());

    runtime
        .shutdown(first.as_ref())
        .await
        .expect("the shutdown stops the monitor");
    assert!(!runtime.monitor.is_running());
    assert_eq!(first.runs.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn keeps_a_claimed_log_row_until_the_shutdown_parks_it() {
    let pricing = support::pricing();
    let mut parts = support::parts_with(Arc::clone(&pricing));
    parts.spend_logs = Some(Arc::new(PostgresSpendLogsWriter {
        store: PostgresStore { pool: None },
    }));
    let runtime = SpendRuntime::new(settings(), parts).expect("the runtime");
    let request = support::request();
    let payload = StaticPayload(PAYLOAD);
    assert!(runtime.writer().update_database(&payload, &request).await);
    assert_eq!(runtime.logs.len(), 1);

    let logging = service();
    runtime
        .shutdown(&logging)
        .await
        .expect("the shutdown parks the row");
    assert_eq!(runtime.logs.len(), 1);
    assert_eq!(logging.runs.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn installs_the_runtime_once_and_maps_the_spend_policy() {
    let environment =
        BTreeMap::from([("LITELLM_ASYNCIO_QUEUE_MAXSIZE".to_owned(), "7".to_owned())]);
    let policy = load_spend_storage_policy(POLICY, &environment).expect("the spend policy");
    let settings =
        SpendRuntimeSettings::from_policy(&policy, &environment).expect("the runtime settings");
    assert!(settings.writer.disable_spend_updates);
    assert_eq!(settings.writer.disable_spend_logs, None);
    assert_eq!(settings.writer.max_budget, Decimal::new(255, 1));
    assert_eq!(settings.writer.proxy_budget_name, "litellm-proxy-budget");
    assert_eq!(settings.queue.queue_capacity, 7);
    assert_eq!(settings.queue.aggregation_threshold, 5);
    assert_eq!(settings.accounting_capacity, 7);

    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(CONFIG)
    .expect("the config");
    let proxy_policy =
        ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).expect("the proxy policy");
    let shared = shared(
        Arc::new(CatalogStore::bundled()),
        ProxiedClient::outbound(&Arc::new(proxy_policy)).expect("the client"),
        BTreeMap::new(),
    )
    .unwrap();
    let slot = Slot::new(&config, &shared);
    let pricing = support::pricing();
    slot.install(settings.clone(), support::parts_with(Arc::clone(&pricing)))
        .expect("the first install");
    let second = slot.install(settings, support::parts_with(pricing));
    assert!(matches!(second, Err(SpendRuntimeError::AlreadyInstalled)));
    assert!(slot.runtime.lock().unwrap().is_some());
}

#[tokio::test]
async fn charges_every_accounting_queue_the_runtime_writer_was_built_with() {
    let source = support::pricing();
    let runtime =
        SpendRuntime::new(settings(), logged_parts(Arc::clone(&source))).expect("the runtime");
    let view = PricingView(source.as_ref());
    let pricing = DailyPricing {
        context: &view,
        zone: source.zone(),
        fallback_moment: Utc::now(),
    };
    let endpoints = support::Endpoints;
    let environment = SpendAccountingEnvironment {
        pricing: &pricing,
        endpoints: &endpoints,
        deployments: None,
    };
    let writer = runtime.writer();
    batch_database_updates(&writer, &accounting_work(), &environment).await;
    let charged = runtime
        .entity
        .flush_aggregated_transactions()
        .expect("the entity queue flushes");
    assert_eq!(
        charged.user_list_transactions.get("u1"),
        Some(&SpendAmount(Decimal::new(25, 2)))
    );
    assert_eq!(charged.key_list_transactions.len(), 1);
    assert_eq!(daily_len(&runtime.daily.user).await, 1);
    assert_eq!(daily_len(&runtime.daily.end_user).await, 1);
    assert_eq!(daily_len(&runtime.daily.agent).await, 1);
    assert_eq!(daily_len(&runtime.daily.team).await, 1);
    assert_eq!(daily_len(&runtime.daily.org).await, 1);
    assert_eq!(daily_len(&runtime.daily.tag).await, 2);
    assert_eq!(runtime.usage.model_usage.len(), 1);
    runtime.shutdown(&service()).await.expect("the shutdown");
}

#[tokio::test]
async fn writes_the_request_tool_usage_and_discovery_from_the_runtime_queues() {
    let (runtime, tool_usage) = runtime_with_tool_usage();
    let kwargs = JsonObject::new();
    let names = ["lookup".to_owned()];
    let mut request = support::request();
    request.kwargs = Some(&kwargs);
    request.response_names = &names;
    assert!(
        runtime
            .writer()
            .update_database(&StaticPayload(PAYLOAD), &request)
            .await
    );
    assert_eq!(tool_usage.len(), 1);
    let tools: Vec<Option<String>> = runtime
        .discovery
        .flush()
        .into_iter()
        .map(|item| item.tool_name)
        .collect();
    assert_eq!(tools, vec![Some("lookup".to_owned())]);
    runtime.shutdown(&service()).await.expect("the shutdown");
}

#[tokio::test]
async fn the_success_callback_charges_the_invoked_tool_names_to_the_usage_and_discovery_queues() {
    let (runtime, tool_usage) = runtime_with_tool_usage();
    let (_sender, tracebacks) = watch::channel(TracebackPolicy::default());
    let write = RuntimeCallbackSpendWrite {
        runtime: Arc::clone(&runtime),
        settings: callback_payload_settings(),
        cache: None,
        clock: Arc::new(SystemPayloadClock),
        session_uuid: "00000000-0000-0000-0000-000000000003".to_owned(),
        tracebacks,
    };
    let mut kwargs: JsonObject = serde_json::from_str(r#"{"model":"gpt-4o"}"#).expect("the kwargs");
    let realtime: Json = serde_json::from_str(
        r#"[{"id":"call-2","type":"function","function":{"name":"speak","arguments":"{}"}}]"#,
    )
    .expect("the realtime tool calls");
    kwargs.insert("realtime_tool_calls".to_owned(), realtime);
    let response: Json = serde_json::from_str(
        r#"{"id":"resp-1","model":"gpt-4o","choices":[{"message":{"tool_calls":[{"id":"call-1","type":"function","function":{"name":"lookup","arguments":"{}"}}]}}]}"#,
    )
    .expect("the tool-calling response");
    let response_names = classify("acompletion", Some(&response)).tool_call_names();
    let realtime_names = invoked_realtime_names(&kwargs);
    let spend = CallbackSpend {
        response: Some(&response),
        response_names: &response_names,
        realtime_names: &realtime_names,
        ..callback_spend(&kwargs)
    };
    assert!(write.write(&spend).await);
    let drained = tool_usage.drain(10);
    let transaction = drained.first().expect("one tool usage transaction");
    assert_eq!(
        transaction.tool_names,
        vec!["lookup".to_owned(), "speak".to_owned()]
    );
    let mut discovered = runtime.discovery.flush();
    assert_eq!(discovered.len(), 1);
    assert_eq!(discovered.remove(0).tool_name.as_deref(), Some("lookup"));
    runtime.shutdown(&service()).await.expect("the shutdown");
}

#[tokio::test]
async fn charges_every_runtime_daily_queue_and_records_the_endpoint() {
    let source = support::pricing();
    let runtime = SpendRuntime::new(settings(), support::parts_with(Arc::clone(&source)))
        .expect("the runtime");
    let mut request = support::request();
    request.team_id = Some("team-1");
    request.org_id = Some("org-1");
    assert!(
        runtime
            .writer()
            .update_database(&StaticPayload(ACCOUNTING_ROW), &request)
            .await
    );
    runtime.shutdown(&service()).await.expect("the shutdown");

    let user = runtime
        .daily
        .user
        .flush_aggregated_daily_rows()
        .await
        .expect("the daily user queue flushes");
    assert_eq!(user.len(), 1);
    let row = user.values().next().expect("the daily user row");
    assert_eq!(
        row.get("endpoint"),
        Some(&SpendColumnValue::Text("/chat/completions".to_owned()))
    );
    assert_eq!(daily_len(&runtime.daily.end_user).await, 1);
    assert_eq!(daily_len(&runtime.daily.agent).await, 1);
    assert_eq!(daily_len(&runtime.daily.team).await, 1);
    assert_eq!(daily_len(&runtime.daily.org).await, 1);
    assert_eq!(daily_len(&runtime.daily.tag).await, 2);
}

#[tokio::test]
async fn builds_both_redis_list_handles_from_a_cache() {
    let cache = support::redis_cache().await;
    let (buffer, publisher) =
        super::handles::build_redis(&settings(), Some(&cache), Arc::new(NoRedisBufferEventSink));
    assert!(buffer.lists.is_some());
    assert!(publisher.lists.is_some());
    let (no_buffer, no_publisher) =
        super::handles::build_redis(&settings(), None, Arc::new(NoRedisBufferEventSink));
    assert!(no_buffer.lists.is_none());
    assert!(no_publisher.lists.is_none());
}

#[test]
fn resolves_the_model_through_the_real_cost_service() {
    let bytes = (BundledCatalog::default().asset)().expect("the bundled catalog is readable");
    let service = service_from(&bytes).expect("the cost service builds");
    assert_eq!(
        service.resolve_model("gpt-4o", Some("openai")),
        Some(ModelIdentity {
            model: "gpt-4o".to_owned(),
            provider: "openai".to_owned(),
        })
    );
    assert!(addr_eq(
        SpendPricingSource::zone(&service),
        &raw const service.database
    ));
}

#[test]
fn delegates_model_identity_through_the_pricing_view() {
    let source = support::pricing();
    let view = PricingView(source.as_ref());
    assert_eq!(
        view.resolve_model("gpt-4o", Some("openai")),
        Some(ModelIdentity {
            model: "gpt-4o".to_owned(),
            provider: "openai".to_owned(),
        })
    );
}

fn moment() -> SpendTimestamp {
    SpendTimestamp::Naive(
        NaiveDateTime::parse_from_str("2026-01-02T03:04:05", "%Y-%m-%dT%H:%M:%S")
            .expect("the timestamp"),
    )
}

fn runtime_with_tool_usage() -> (Arc<SpendRuntime>, Arc<UsageQueue<ToolUsageTransaction>>) {
    let runtime =
        SpendRuntime::new(settings(), logged_parts(support::pricing())).expect("the runtime");
    let tool_usage = Arc::clone(&runtime.usage.tool_usage);
    (runtime, tool_usage)
}

fn callback_spend(kwargs: &JsonObject) -> CallbackSpend<'_> {
    CallbackSpend {
        kwargs,
        response: None,
        response_names: &[],
        realtime_names: &[],
        response_cost: Decimal::new(25, 2),
        token: Some("hashed-key"),
        user_id: Some("u1"),
        end_user_id: None,
        team_id: None,
        org_id: None,
        project_id: None,
        start_time: moment(),
        end_time: moment(),
    }
}

fn callback_payload_settings() -> SpendPayloadSettings {
    SpendPayloadSettings {
        storage: SpendStoragePolicy {
            sanitize: SpendSanitizePolicy {
                store_bodies: false,
                max_string_length: 2048,
            },
            turn_off_message_logging: false,
        },
        missing_session_id: None,
        end_user: EndUserCostTrackingSettings::default(),
    }
}

#[tokio::test]
async fn the_callback_write_admits_the_success_row_and_answers_true() {
    let runtime = Arc::new(
        SpendRuntime::new(settings(), support::parts_with(support::pricing()))
            .expect("the runtime"),
    );
    let (_sender, tracebacks) = watch::channel(TracebackPolicy::default());
    let write = RuntimeCallbackSpendWrite {
        runtime: Arc::clone(&runtime),
        settings: callback_payload_settings(),
        cache: None,
        clock: Arc::new(SystemPayloadClock),
        session_uuid: "00000000-0000-0000-0000-000000000001".to_owned(),
        tracebacks,
    };
    let kwargs: JsonObject =
        serde_json::from_str(r#"{"model": "gpt-4o"}"#).expect("the callback kwargs");
    let spend = callback_spend(&kwargs);
    assert!(write.write(&spend).await);
    runtime
        .shutdown(&service())
        .await
        .expect("the shutdown drains the accounting worker");
    let charged = runtime
        .entity
        .flush_aggregated_transactions()
        .expect("the entity queue flushes");
    assert_eq!(
        charged.user_list_transactions.get("u1"),
        Some(&SpendAmount(Decimal::new(25, 2)))
    );
}

#[tokio::test]
async fn a_second_batch_retrieve_does_not_charge_the_same_row_again() {
    let (_fixture, store) = spend_logs_store().await;
    let mut parts = support::parts_with(support::pricing());
    parts.spend_logs = Some(Arc::new(PostgresSpendLogsWriter { store }));
    let runtime = Arc::new(SpendRuntime::new(settings(), parts).expect("the runtime"));
    let (_sender, tracebacks) = watch::channel(TracebackPolicy::default());
    let write = RuntimeCallbackSpendWrite {
        runtime: Arc::clone(&runtime),
        settings: callback_payload_settings(),
        cache: None,
        clock: Arc::new(SystemPayloadClock),
        session_uuid: "00000000-0000-0000-0000-000000000002".to_owned(),
        tracebacks,
    };
    let kwargs: JsonObject = serde_json::from_str(
        r#"{"model":"gpt-4o","call_type":"aretrieve_batch","litellm_call_id":"batch-1"}"#,
    )
    .expect("the callback kwargs");
    let spend = callback_spend(&kwargs);
    assert!(write.write(&spend).await);
    assert!(!write.write(&spend).await);
    runtime
        .shutdown(&service())
        .await
        .expect("the shutdown drains the accounting worker");
}

fn memory_tier() -> Arc<LocalMemoryOps> {
    let clock: Clock = Arc::new(|| 1_000.0_f64);
    Arc::new(LocalMemoryOps::new(1024_i64, clock).unwrap())
}

// Flush parts over a store with no pool: attaching never opens a connection.
fn flush_parts() -> Arc<SpendFlushParts> {
    let settings = DualCacheSettings {
        default_in_memory_ttl: Some(600.0_f64),
        default_redis_ttl: None,
        batch_cache_expiry: None,
        max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
        redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
    };
    let store = PostgresStore { pool: None };
    Arc::new(SpendFlushParts {
        store: Arc::new(PostgresStore::clone(&store)),
        user_api_keys: Arc::new(gateway_cache(
            memory_tier(),
            memory_tier(),
            None,
            settings,
            600.0_f64,
        )),
        spend_counters: Arc::new(DualCache::new(memory_tier(), None, settings)),
        window_store: WindowSpendStore::from_store(PostgresStore::clone(&store)),
        window_logs: SqlWindowSpendLogs {
            store: PostgresStore::clone(&store),
        },
        daily: Arc::new(DailyCommitParts {
            writer: Arc::new(PostgresDailyChunks { store }),
            retries: 3,
            clock: Arc::new(SystemWriteClock),
            jitter: Arc::new(SystemJitter::try_new().unwrap()),
            pause: Arc::new(TokioPause),
            failures: Arc::new(NoSpendLogFailureSink),
        }),
        canceller: Arc::new(TlsCanceller { tls: NoTls }),
    })
}

#[tokio::test]
async fn runtime_attach_flush_keeps_one_parts() {
    let runtime = SpendRuntime::new(settings(), support::parts_with(support::pricing()))
        .expect("the runtime");
    assert!(runtime.flush.lock().unwrap().is_none());
    let first = flush_parts();
    runtime.attach_flush(Arc::clone(&first)).unwrap();
    let second = runtime.attach_flush(flush_parts());
    assert!(matches!(second, Err(SpendRuntimeError::FlushAttached)));
    let attached = runtime.flush.lock().unwrap().clone().unwrap();
    assert!(Arc::ptr_eq(&attached, &first));
}

#[tokio::test]
async fn runtime_keeps_the_given_leases() {
    let parts = support::parts_with(support::pricing());
    let given = Arc::clone(&parts.leases);
    let runtime = SpendRuntime::new(settings(), parts).expect("the runtime");
    assert!(Arc::ptr_eq(&runtime.leases, &given));
    assert_eq!(Arc::strong_count(&given), 2);
}

#[tokio::test]
async fn runtime_usage_queues_are_built_once() {
    let parts = support::parts_with(support::pricing());
    let given = Arc::clone(&parts.pricing);
    let runtime = SpendRuntime::new(settings(), parts).expect("the runtime");
    let queued = queued_spend_transactions(&RequestUsageQueues {
        logs: &runtime.logs,
        tool_usage: &runtime.usage.tool_usage,
        model_usage: &runtime.usage.model_usage,
        turns: &runtime.usage.turns,
        baseline: &runtime.usage.baseline,
        funnel: &runtime.usage.funnel,
    });
    assert_eq!(queued, 0);
    let rollups = &runtime.usage.guardrail_rollups;
    assert!(rollups.lock().unwrap().metrics.is_empty());
    assert!(rollups.lock().unwrap().units.is_empty());
    assert!(Arc::ptr_eq(&runtime.pricing, &given));
    runtime.shutdown(&service()).await.expect("the shutdown");
}

#[tokio::test]
async fn runtime_usage_reaches_the_writer_only_with_spend_logs() {
    let bare = SpendRuntime::new(settings(), support::parts_with(support::pricing()))
        .expect("the runtime");
    let bare_writer = bare.writer();
    assert!(bare_writer.queues.tool_usage.is_none());
    assert!(bare_writer.queues.model_usage.is_none());
    assert!(bare_writer.queues.turns.is_none());
    let logged =
        SpendRuntime::new(settings(), logged_parts(support::pricing())).expect("the runtime");
    let writer = logged.writer();
    assert!(
        writer
            .queues
            .tool_usage
            .is_some_and(|queue| ptr::eq(queue, Arc::as_ptr(&logged.usage.tool_usage)))
    );
    assert!(
        writer
            .queues
            .model_usage
            .is_some_and(|queue| ptr::eq(queue, Arc::as_ptr(&logged.usage.model_usage)))
    );
    let turns = writer
        .queues
        .turns
        .as_ref()
        .expect("the logged runtime wires the turn queues");
    assert!(ptr::eq(turns.turns, Arc::as_ptr(&logged.usage.turns)));
    assert!(ptr::eq(turns.baseline, Arc::as_ptr(&logged.usage.baseline)));
    assert!(ptr::eq(turns.logs, Arc::as_ptr(&logged.logs)));
}

#[tokio::test]
async fn runtime_usage_reaches_the_accounting_worker_only_with_spend_logs() {
    let request = support::request();
    let payload = StaticPayload(PAYLOAD);
    let bare = SpendRuntime::new(settings(), support::parts_with(support::pricing()))
        .expect("the runtime");
    assert!(bare.writer().update_database(&payload, &request).await);
    bare.shutdown(&service()).await.expect("the shutdown");
    assert_eq!(bare.usage.model_usage.len(), 0);
    let logged =
        SpendRuntime::new(settings(), logged_parts(support::pricing())).expect("the runtime");
    assert!(logged.writer().update_database(&payload, &request).await);
    logged.shutdown(&service()).await.expect("the shutdown");
    assert_eq!(logged.usage.model_usage.len(), 1);
}

fn callback_write(runtime: &Arc<SpendRuntime>, session_uuid: &str) -> RuntimeCallbackSpendWrite {
    let (_sender, tracebacks) = watch::channel(TracebackPolicy::default());
    RuntimeCallbackSpendWrite {
        runtime: Arc::clone(runtime),
        settings: callback_payload_settings(),
        cache: None,
        clock: Arc::new(SystemPayloadClock),
        session_uuid: session_uuid.to_owned(),
        tracebacks,
    }
}

#[tokio::test]
async fn runtime_turns_reach_the_runtime_queue() {
    let runtime =
        SpendRuntime::new(settings(), logged_parts(support::pricing())).expect("the runtime");
    let kwargs = support::routed_kwargs();
    let spend = callback_spend(&kwargs);
    let write = callback_write(&runtime, "sess-1");
    assert!(write.write(&spend).await);
    let turns = runtime.usage.turns.drain(10);
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].api_key, support::ROUTED_API_KEY);
    assert_eq!(turns[0].session_id, "sess-1");
    assert_eq!(turns[0].router_name, "auto-router");
    assert_eq!(turns[0].user_id, "u1");
    let lease = runtime.usage.baseline.lease(usize::MAX);
    assert!(lease.records.is_empty());
    drop(lease);
    runtime.shutdown(&service()).await.expect("the shutdown");
}

#[tokio::test]
async fn runtime_turns_need_spend_logs() {
    let runtime = SpendRuntime::new(settings(), support::parts_with(support::pricing()))
        .expect("the runtime");
    assert!(runtime.writer().queues.turns.is_none());
    let kwargs = support::routed_kwargs();
    let spend = callback_spend(&kwargs);
    let write = callback_write(&runtime, "sess-1");
    assert!(write.write(&spend).await);
    assert!(runtime.usage.turns.is_empty());
    let lease = runtime.usage.baseline.lease(usize::MAX);
    assert!(lease.records.is_empty());
    drop(lease);
    runtime.shutdown(&service()).await.expect("the shutdown");
}

#[tokio::test]
async fn runtime_turns_capture_the_baseline() {
    let runtime =
        SpendRuntime::new(settings(), logged_parts(support::pricing())).expect("the runtime");
    let captured = support::captured_observation("sess-1");
    let kwargs = support::captured_kwargs(&captured);
    let spend = callback_spend(&kwargs);
    let write = callback_write(&runtime, "sess-1");
    assert!(write.write(&spend).await);
    assert!(runtime.usage.turns.is_empty());
    let lease = runtime.usage.baseline.lease(usize::MAX);
    assert_eq!(lease.records.len(), 1);
    assert_eq!(lease.records[0].record.api_key, support::ROUTED_API_KEY);
    assert_eq!(lease.records[0].record.session_id, "sess-1");
    assert_eq!(lease.records[0].record.router_name, "auto-router");
    drop(lease);
    runtime.shutdown(&service()).await.expect("the shutdown");
}

#[rstest]
#[case::unset(
    None,
    Some(StatementLimits {
        max_bytes: 2_000_000,
        max_rows: 100,
    })
)]
#[case::five_rows(
    Some("5"),
    Some(StatementLimits {
        max_bytes: 2_000_000,
        max_rows: 5,
    })
)]
#[case::not_a_number(Some("x"), None)]
fn runtime_settings_read_the_statement_limits(
    #[case] rows: Option<&str>,
    #[case] expected: Option<StatementLimits>,
) {
    let environment: BTreeMap<String, String> = rows
        .map(|value| {
            (
                "SPEND_LOG_WRITE_BATCH_MAX_ROWS".to_owned(),
                value.to_owned(),
            )
        })
        .into_iter()
        .collect();
    let policy = load_spend_storage_policy(POLICY, &environment).expect("the spend policy");
    let settings = SpendRuntimeSettings::from_policy(&policy, &environment);
    match expected {
        Some(limits) => assert_eq!(settings.unwrap().statement_limits, limits),
        None => assert!(matches!(
            settings,
            Err(SpendRuntimeError::StatementLimits(_))
        )),
    }
}

#[rstest]
#[case::unset(None)]
#[case::set(Some("http://spend-logs.internal"))]
fn runtime_settings_read_the_spend_logs_url(#[case] url: Option<&str>) {
    let environment: BTreeMap<String, String> = url
        .map(|value| ("SPEND_LOGS_URL".to_owned(), value.to_owned()))
        .into_iter()
        .collect();
    let policy = load_spend_storage_policy(POLICY, &environment).expect("the spend policy");
    let settings =
        SpendRuntimeSettings::from_policy(&policy, &environment).expect("the runtime settings");
    assert_eq!(settings.spend_logs_url.as_deref(), url);
}

#[tokio::test]
async fn runtime_pricing_builds_from_the_cost_recipe() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(CONFIG)
    .expect("the config");
    let proxy_policy =
        ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).expect("the proxy policy");
    let http = ProxiedClient::outbound(&Arc::new(proxy_policy)).expect("the client");
    let environment = BTreeMap::new();
    let catalog = BundledCatalog::default().get();
    let overrides = Arc::new(RuntimeOverrides::default());
    let inputs = CostInputs {
        environment: &environment,
        bundled_catalog: &catalog,
        http: &http,
        overrides: &overrides,
    };
    let service = build_cost_service(&config, inputs, TimeZoneDatabase::none())
        .expect("the cost service builds");
    let view = PricingView(&service);
    assert_eq!(
        view.resolve_model("gpt-4o", Some("openai")),
        Some(ModelIdentity {
            model: "gpt-4o".to_owned(),
            provider: "openai".to_owned(),
        })
    );
}
