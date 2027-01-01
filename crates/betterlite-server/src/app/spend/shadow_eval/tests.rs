#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;
use std::sync::Arc;

use axum::Router;
use axum::http::{StatusCode, header};
use axum::routing::post;
use axum::serve;
use betterlite_config::loader::ConfigLoader;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::shadow_tables::rows::{FunnelStage, ShadowTables as _};
use betterlite_logging::registry::phases::CallbackList;
use betterlite_models::decisions::Json;
use betterlite_server_inference::shadow_eval_job_loading::admission::job_spend_counter_key;
use betterlite_server_inference::shadow_eval_job_loading::jobs::{
    ActiveShadowEvalJob, ShadowEvalDirection,
};
use betterlite_server_inference::shadow_eval_logger::logger::SHADOW_EVAL_CALLBACK_NAME;
use betterlite_server_inference::shadow_eval_logger::traits::ShadowEvaluationCall;
use chrono::Utc;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use serde::Deserialize;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio_util::task::TaskTracker;

use super::{ShadowWiringError, shadow_eval_startup};
use crate::app::inference::router_completion::tests::install_router;
use crate::app::spend::budget::shadow_spend;
use crate::app::spend::start;
use crate::routes::tests::{ReplicaPair, empty_config, state_for, state_over};
use crate::spend::callbacks::logger::CALLBACK_NAME;
use crate::spend::startup::shadow::StoreShadowTables;
use crate::spend::startup::tests::{runtime_over, with_runtime};
use crate::state::ServerState;

const SHADOW_ANSWER: &str = r#"{"id":"shadow","object":"chat.completion","created":1,"model":"gpt-4o","choices":[{"index":0,"message":{"role":"assistant","content":"Hello from the shadow"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1000,"completion_tokens":1000,"total_tokens":2000}}"#;
const JUDGE_ANSWER: &str = r#"{"id":"judge","object":"chat.completion","created":1,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"{\"preference\": \"tie\", \"confidence\": 0.5}"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1000,"completion_tokens":1000,"total_tokens":2000}}"#;

const REVERSE_JOB: &str = r#"INSERT INTO "LiteLLM_ShadowEvalJob"
    ("id", "group_id", "target_type", "target_id", "router_name", "direction", "baseline_model",
     "judge_model", "shadow_percentage", "max_turns", "max_budget", "ends_at")
VALUES ('job-1', 'group-1', 'key', 'shadowed-key', 'shadow-router', 'reverse', 'baseline',
        'judge', 100, 10, 10, '2999-01-01 00:00:00')"#;

const ATTEMPTS_SQL: &str = r#"SELECT "router_name", "outcome", "shadow_model", "error",
       "confidence"::numeric AS "confidence", "shadow_cost"::numeric AS "shadow_cost",
       "judge_cost"::numeric AS "judge_cost",
       "shadow_classifier_cost"::numeric AS "classifier_cost"
FROM "LiteLLM_ShadowEvalAttempt" WHERE "job_id" = 'job-1'"#;

#[derive(Deserialize)]
struct Sent {
    model: String,
}

// the judge deployment serves gpt-4o-mini, so the one mock tells the two legs apart by the upstream model
fn answer(body: &str) -> &'static str {
    let sent: Sent = serde_json::from_str(body).unwrap();
    if sent.model == "gpt-4o-mini" {
        JUDGE_ANSWER
    } else {
        SHADOW_ANSWER
    }
}

async fn upstream(servers: &mut JoinSet<()>) -> String {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|body: String| async move {
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/json")],
                answer(&body),
            )
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    servers.spawn(async move {
        serve(listener, app).await.unwrap();
    });
    base
}

fn pool_less() -> RoutedStores {
    RoutedStores::writer_only(Arc::new(PostgresStore { pool: None }))
}

fn successes_named(state: &ServerState, name: &str) -> usize {
    let registry = state.shared.callbacks.read().unwrap();
    registry
        .list_identities(CallbackList::Success)
        .iter()
        .filter(|identity| identity.class_name == name)
        .count()
}

#[tokio::test]
async fn shadow_wiring_without_database_builds_nothing() {
    let state = state_for(&empty_config());
    let built = shadow_eval_startup(&state, &TaskTracker::new()).unwrap();
    assert!(built.is_none());
}

#[tokio::test]
async fn shadow_wiring_funnel_follows_the_runtime_slot() {
    let state = state_over(&empty_config(), Some(pool_less()));
    let startup = shadow_eval_startup(&state, &TaskTracker::new())
        .unwrap()
        .unwrap();
    startup.funnel.record("job-1", FunnelStage::Withheld);
    let donor = with_runtime(&empty_config(), BTreeMap::new(), false);
    let runtime = Arc::clone(donor.shared.spend_runtime.get().unwrap());
    let installed = state
        .shared
        .spend_runtime
        .get_or_init(|| Arc::clone(&runtime));
    assert!(Arc::ptr_eq(installed, &runtime));
    assert_eq!(runtime.usage.funnel.pending_events(), 0);
    startup.funnel.record("job-1", FunnelStage::Withheld);
    assert_eq!(runtime.usage.funnel.pending_events(), 1);
}

#[tokio::test]
async fn shadow_wiring_build_error_registers_no_logger() {
    let mut config = empty_config();
    config.sections.token_counting.max_exact_chars = NonZeroUsize::MAX;
    let state = with_runtime(&config, BTreeMap::new(), true);
    let built = shadow_eval_startup(&state, &TaskTracker::new());
    assert!(matches!(built, Err(ShadowWiringError::Router(_))));
    start(&state).await;
    assert_eq!(successes_named(&state, CALLBACK_NAME), 1);
    assert_eq!(successes_named(&state, SHADOW_EVAL_CALLBACK_NAME), 0);
}

fn routed_config(base: &str) -> String {
    format!(
        "model_list:\n  - model_name: baseline\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: {base}\n      api_key: fixture-key\n  - model_name: judge\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: {base}\n      api_key: fixture-key\n"
    )
}

fn sampled_call(job: ActiveShadowEvalJob) -> ShadowEvaluationCall {
    let message: Json = serde_json::from_str(r#"{"role":"user","content":"hi"}"#).unwrap();
    ShadowEvaluationCall {
        job,
        request_id: "request-1".to_owned(),
        messages: vec![message],
        real_text: "Hello from the real model".to_owned(),
        real_model: "gpt-4o".to_owned(),
        real_cost: Decimal::ZERO,
        real_classifier_cost: Decimal::ZERO,
        real_cache_hit: false,
        control_tier: None,
        shadow_params: IndexMap::new(),
        parent_metadata: IndexMap::new(),
    }
}

// a job whose cross-pod counter already holds its budget is withheld, and the stage lands in the installed runtime
#[tokio::test]
async fn shadow_wiring_withholds_a_spent_job_through_the_funnel() {
    let state = with_runtime(&empty_config(), BTreeMap::new(), true);
    let startup = shadow_eval_startup(&state, &TaskTracker::new())
        .unwrap()
        .unwrap();
    (shadow_spend(&state.shared).write_spend)(job_spend_counter_key("job-1"), Decimal::TEN)
        .await
        .unwrap();
    let job = ActiveShadowEvalJob {
        id: "job-1".to_owned(),
        router_name: "shadow-router".to_owned(),
        arm_router_names: vec!["shadow-router".to_owned()],
        models: BTreeSet::new(),
        direction: ShadowEvalDirection::Reverse,
        baseline_model: Some("baseline".to_owned()),
        shadow_percentage: 100.0_f64,
        judge_model: "judge".to_owned(),
        max_turns: 10_i64,
        max_budget: Some(Decimal::TEN),
        ends_at: Utc::now(),
        attempts: 0_i64,
        spend: Decimal::ZERO,
    };
    startup.evaluation.evaluate(sampled_call(job)).await;
    let runtime = state.shared.spend_runtime.get().unwrap();
    assert_eq!(runtime.usage.funnel.pending_events(), 1);
}

#[tokio::test]
async fn shadow_wiring_evaluates_through_router_and_database() {
    let mut servers = JoinSet::new();
    let base = upstream(&mut servers).await;
    let pair = ReplicaPair::open().await;
    pair.seed(REVERSE_JOB).await;
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&routed_config(&base))
    .unwrap();
    let state = runtime_over(&config, BTreeMap::new(), Some(pair.stores.clone()));
    assert!(install_router(&state, false));
    let startup = shadow_eval_startup(&state, &TaskTracker::new())
        .unwrap()
        .unwrap();
    let tables = StoreShadowTables {
        store: Arc::clone(&pair.stores.writer),
    };
    let rows = tables.find_active_jobs(Utc::now()).await.unwrap();
    assert_eq!(rows.len(), 1);
    let job = ActiveShadowEvalJob::from_row(&rows[0], 0, Decimal::ZERO).unwrap();
    startup.evaluation.evaluate(sampled_call(job)).await;
    let client = pair.stores.writer.session().await.unwrap();
    let attempts = client.query(ATTEMPTS_SQL, &[]).await.unwrap();
    assert_eq!(attempts.len(), 1);
    let attempt = &attempts[0];
    let error: Option<String> = attempt.get("error");
    assert!(error.is_none(), "the attempt failed: {error:?}");
    assert_eq!(attempt.get::<_, String>("outcome"), "tie");
    assert_eq!(attempt.get::<_, String>("router_name"), "shadow-router");
    assert_eq!(
        attempt.get::<_, Option<String>>("shadow_model").as_deref(),
        Some("gpt-4o")
    );
    assert_eq!(
        attempt.get::<_, Option<Decimal>>("confidence"),
        Some(Decimal::new(5, 1))
    );
    let shadow_cost: Decimal = attempt.get("shadow_cost");
    assert!(shadow_cost > Decimal::ZERO);
    let eval_spend = shadow_cost
        .checked_add(attempt.get("judge_cost"))
        .and_then(|spend| spend.checked_add(attempt.get("classifier_cost")))
        .unwrap();
    drop(client);
    let counter_key = job_spend_counter_key("job-1");
    let counted =
        (shadow_spend(&state.shared).read_spend)(counter_key, Decimal::ZERO, Decimal::MAX)
            .await
            .unwrap();
    assert_eq!(counted.round_dp(10), eval_spend.round_dp(10));
    servers.shutdown().await;
    pair.close().await;
}
