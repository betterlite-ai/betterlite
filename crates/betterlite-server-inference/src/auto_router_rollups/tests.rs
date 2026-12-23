#![cfg(test)]

use std::sync::Arc;

use betterlite_db::autorouter_drain::{AutoRouterDrain, PostgresTurns};
use betterlite_db::autorouter_facts::AutorouterFactsError;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::auxiliary_repository::session::AutoRouterSessionRepository;
use betterlite_db::baseline::flush::queue::BaselineQueue;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::migration_ledger::lock::SystemJitter;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::request_usage::AutorouterQueues;
use betterlite_db::request_usage::queues::{UsageQueue, UsageQueueError};
use betterlite_db::spend_log_storage::rows::SpendLogQueue;
use betterlite_db::tool_spend::TokioPause;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_router::routing_baselines::collector::CapturedObservation;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rstest::rstest;
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;
use tokio_util::sync::CancellationToken;

use super::{Admission, LoggedTurn, RollupError, flush, latest};

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn database() -> (PostgresFixture, PostgresTurns) {
    let url = Environment::parse_from(["rollups"])
        .url
        .map(SecretString::from);
    let schema = catalog_statements(&PACKAGED_CATALOGS).unwrap();
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), schema)
        .resolve()
        .await
        .unwrap();
    let config = fixture.options.url.expose_secret().parse().unwrap();
    let manager = Manager::new(config, NoTls);
    let pool = Pool::builder(manager).max_size(4).build().unwrap();
    let store = PostgresStore { pool: Some(pool) };
    (fixture, PostgresTurns { store })
}

fn logged(model: &str, time: &str, usage: &str) -> LoggedTurn {
    let mut log: LoggedTurn = serde_json::from_str(
        r#"{
        "request_id":"served","status":"success","api_key":"hash","user":"one",
        "session_id":"chat","model":"a","startTime":"2026-01-01","spend":0.5,
        "prompt_tokens":3,"completion_tokens":2,"metadata":{"routing_decision":{
        "router_model_name":"router","router_type":"quality","tier":"high",
        "savings_baseline_model":"base","classifier_cost":0.125}}}"#,
    )
    .unwrap();
    log.start_time = format!("2026-01-01T{time}");
    log.model = model.to_owned();
    log.metadata.usage_object = serde_json::from_str(usage).unwrap();
    log
}

fn capture() -> CapturedObservation {
    let observation = serde_json::from_str(
        r#"{"request_id":"pre","started_at":1,"available_at":2,
        "outcome":"uncertain","baseline_equivalent":false,"reason":"observation_unavailable"}"#,
    )
    .unwrap();
    CapturedObservation {
        scope: format!("autorouter-baseline:v3:{}", "a".repeat(64)),
        api_key_hash: "hash".to_owned(),
        session_id: "chat".to_owned(),
        router_name: "router".to_owned(),
        baseline_model: "base".to_owned(),
        model: "a".to_owned(),
        prices: Some(serde_json::from_str(r#"{"input_cost_per_token":0.25}"#).unwrap()),
        observation,
    }
}

async fn observations(queues: &AutorouterQueues<'_>) {
    let mut log = logged("a", "00:00:00", "null");
    let admitted = log.enqueue(queues, Some(capture()), None).await.unwrap();
    assert_eq!(admitted, Admission::Observed);
    assert!(queues.turns.is_empty());
    let lease = queues.baseline.lease(1);
    let record = &lease.records.first().unwrap().record;
    assert_eq!(record.observation.request_id, "served");
    assert_eq!(record.pricing.classifier_cost, Decimal::new(125, 3));
    assert_eq!(record.pricing.prices.as_ref().unwrap().len(), 1);
    assert_eq!(record.turn.as_ref().unwrap().spend, Decimal::new(625, 3));
    drop(lease);
    let mut foreign = capture();
    foreign.api_key_hash = "someone-else".to_owned();
    let rejected = log.enqueue(queues, Some(foreign), None).await.unwrap();
    assert_eq!(rejected, Admission::Retained);
    assert_eq!(queues.turns.drain(1)[0].api_key, "hash");
    log.metadata.baseline_observation = Some("unreadable".to_owned());
    let retained = log.enqueue(queues, None, None).await.unwrap();
    assert_eq!(retained, Admission::Retained);
    assert_eq!(queues.turns.drain(1)[0].model, "a");
    log.metadata.internal_call_origin = Some("shadow_eval".to_owned());
    let excluded = log.enqueue(queues, None, None).await.unwrap();
    assert_eq!(excluded, Admission::Excluded);
    assert!(queues.turns.is_empty());
}

const HIT: &str = r#"{"cache_read_input_tokens":1}"#;
const WRITE: &str = r#"{"cache_creation_input_tokens":2}"#;
const MISS: &str = r#"{"cache_read_input_tokens":0}"#;

async fn batch(drain: &AutoRouterDrain<'_, PostgresTurns>, logs: Vec<LoggedTurn>) {
    let queues = AutorouterQueues {
        turns: &UsageQueue::new(10).unwrap(),
        baseline: &BaselineQueue::new(1).unwrap(),
        logs: &SpendLogQueue::new(1024),
    };
    for mut log in logs {
        log.session_id = Some("z".repeat(257));
        let admission = log.enqueue(&queues, None, None).await.unwrap();
        assert_eq!(admission, Admission::Queued);
    }
    flush(queues.turns, drain, &CancellationToken::new())
        .await
        .unwrap();
    assert!(queues.turns.is_empty());
}

async fn check_rows(store: &PostgresStore) {
    let client = store.session().await.unwrap();
    let row = client
        .query_one(
            r#"SELECT ARRAY[k.turns,k.unordered_turns,k.first_visit_turns,
        k.first_visit_hits,k.same_model_turns,k.same_model_hits,k.return_turns,k.return_hits,
        k.return_within_ttl_misses,k.return_expired_misses,k.ttl_5m_turns,k.ttl_1h_turns,
        k.cache_hits,k.covered_turns,k.classifier_cost_recorded_turns],k.total_tokens,
        k.first_turn_at::text,k.last_turn_at::text,to_jsonb(k)=to_jsonb(u)-'user_id',
        k.models->'a'->>'ttl' FROM "LiteLLM_AutoRouterSession" k
        JOIN "LiteLLM_AutoRouterUserSession" u USING(api_key,session_id,router_name)"#,
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        row.get::<_, Vec<i32>>(0),
        [7_i32, 1, 2, 1, 1, 1, 3, 1, 1, 1, 1, 1, 3, 7, 7]
    );
    assert_eq!(row.get::<_, i64>(1), 35);
    assert_eq!(row.get::<_, String>(2), "2025-12-31 23:00:00");
    assert_eq!(row.get::<_, String>(3), "2026-01-01 00:05:01");
    assert!(row.get::<_, bool>(4));
    assert_eq!(row.get::<_, String>(5), "300");
}

async fn read_latest(store: &PostgresStore) {
    let availability = Availability::default();
    let client = PrismaClient {
        writer: store,
        reader: store,
        availability: &availability,
    };
    let repo =
        AutoRouterSessionRepository::new(Some(client), Arc::new(|_| Box::pin(async { Ok(()) })));
    let session = "z".repeat(257);
    let row = latest(&repo, "hash", &session).await.unwrap().unwrap();
    assert_eq!(row.last_model, "a");
    assert_eq!(row.estimated_turns, 1);
    assert_eq!(row.estimated_actual_spend, Decimal::new(625, 3));
    assert_eq!(row.estimated_saved_spend, Decimal::new(25, 2));
    assert_eq!(row.saved_spend, Decimal::new(25, 2));
    assert_eq!(row.estimated_baseline_models.get("base"), Some(&1));
    assert_eq!(row.spend, Decimal::new(4375, 3));
    assert_eq!(row.classifier_cost, Decimal::new(875, 3));
    assert_eq!(row.tier_turns.get("high"), Some(&7));
    assert_eq!(row.baseline_model(), Some("base"));
    assert!(latest(&repo, "other", &session).await.unwrap().is_none());
}

async fn failed_partition(drain: &AutoRouterDrain<'_, PostgresTurns>) {
    let client = drain.writer.store.session().await.unwrap();
    client
        .batch_execute(r#"ALTER TABLE "LiteLLM_AutoRouterUserSession" ADD CHECK (turns <= 7)"#)
        .await
        .unwrap();
    let first = logged("a", "00:06:00", HIT);
    let mut other = first.clone();
    other.user = "two".to_owned();
    batch(drain, vec![first.clone(), first, other]).await;
    let row = client
        .query_one(
            r#"SELECT k.turns,u.turns,u.api_key FROM "LiteLLM_AutoRouterSession" k
        CROSS JOIN "LiteLLM_AutoRouterUserSession" u WHERE u.user_id='two'"#,
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, i32>(0), 7);
    assert_eq!(row.get::<_, i32>(1), 1);
    assert_eq!(row.get::<_, String>(2), "hash");
}

#[tokio::test]
async fn auto_router_rollups_behaviors() {
    let queues = AutorouterQueues {
        turns: &UsageQueue::new(1).unwrap(),
        baseline: &BaselineQueue::new(2).unwrap(),
        logs: &SpendLogQueue::new(1024),
    };
    observations(&queues).await;
    let (fixture, writer) = database().await;
    let jitter = SystemJitter::try_new().unwrap();
    let drain = AutoRouterDrain::new(&writer, &jitter, &TokioPause);
    batch(&drain, vec![logged("a", "00:00:00", WRITE)]).await;
    tokio::join!(
        batch(&drain, vec![logged("b", "00:01:00", HIT)]),
        batch(&drain, vec![logged("b", "00:01:00", HIT)])
    );
    let mut priced = logged("a", "00:05:01", MISS);
    priced.saved_spend = Decimal::new(25, 2);
    priced.metadata.autorouter_savings = Some(priced.saved_spend);
    priced.metadata.autorouter_savings_estimate =
        serde_json::from_str(r#"{"version":3,"status":"estimated"}"#).unwrap();
    batch(
        &drain,
        vec![
            priced,
            logged("a", "00:05:00", MISS),
            logged("b", "00:05:00", HIT),
        ],
    )
    .await;
    let hour = r#"{"prompt_tokens_details":{"cache_creation_token_details":{"ephemeral_1h_input_tokens":1}}}"#;
    batch(&drain, vec![logged("a", "00:00:00+01:00", hour)]).await;
    check_rows(&writer.store).await;
    read_latest(&writer.store).await;
    failed_partition(&drain).await;
    writer.store.pool.unwrap().close();
    fixture.close_async().await.unwrap();
}

#[rstest]
#[case::limit(256, None)]
#[case::digest(
    257,
    Some("sha256:2af8c99ccdd8c38da1e1920a94e600700a4457cba16aa693f5903d298726d699")
)]
#[tokio::test(start_paused = true)]
async fn auto_router_rollups_boundaries(#[case] size: usize, #[case] digest: Option<&str>) {
    let mut log = logged("a", "00:00:00", "null");
    let session = "\u{fc}".repeat(size);
    log.session_id = Some(session.clone());
    let turn = log.transaction().unwrap().unwrap();
    assert_eq!(turn.session_id, digest.unwrap_or(&session));
    assert!(!turn.covered.0);
    assert!(turn.cache_touched.0);
    let queue = UsageQueue::new(1).unwrap();
    queue.push(turn).await.unwrap();
    let stop = CancellationToken::new();
    stop.cancel();
    let writer = PostgresTurns {
        store: PostgresStore { pool: None },
    };
    let jitter = SystemJitter::try_new().unwrap();
    let drain = AutoRouterDrain::new(&writer, &jitter, &TokioPause);
    assert!(matches!(
        flush(&queue, &drain, &stop).await,
        Err(RollupError::Cancelled)
    ));
    let queues = AutorouterQueues {
        turns: &queue,
        logs: &SpendLogQueue::new(1),
        baseline: &BaselineQueue::new(1).unwrap(),
    };
    let waiting = log.enqueue(&queues, None, None).await;
    assert!(matches!(waiting, Err(RollupError::Timeout(_))));
    assert_eq!(queue.close(), 1);
    assert!(matches!(
        log.enqueue(&queues, None, None).await,
        Err(RollupError::Queue(UsageQueueError::Closed))
    ));
    log.prompt_tokens = i64::MAX;
    assert!(matches!(
        log.transaction(),
        Err(RollupError::Facts(AutorouterFactsError::TokenTotalOverflow))
    ));
}
