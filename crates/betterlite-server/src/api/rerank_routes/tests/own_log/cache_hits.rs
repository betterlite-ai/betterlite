use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use axum::extract::Extension;
use axum::http::StatusCode;
use betterlite_cache::handler::retrieve::ReplacedRead;
use betterlite_cache::types::call_type::CachingSupportedCallType;
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_server_base::auth_context::testing::master_caller;
use rust_decimal::Decimal;
use tower::ServiceExt as _;

use super::{BILLED, CALL_ID, HEADERS, HIT_ID, ReadClock, cache_request};
use crate::api::rerank_routes::direct::DirectRerank;
use crate::api::rerank_routes::handler::rerank_args;
use crate::api::rerank_routes::routes;
use crate::api::rerank_routes::tests::hosted::server;
use crate::api::rerank_routes::tests::live_secrets::Live;
use crate::api::rerank_routes::tests::{PATH, request};
use crate::app::inference::attempt_logging::own_call::tests::{
    cache_locally, cache_written, hit_and_miss, record_own,
};
use crate::app::inference::evals::tests::capture;
use crate::app::inference::response_cache::step::{AttemptInput, CallTarget, ResponseCacheStep};
use crate::routes::chat::call_hooks::tests::drain_tasks;

#[tokio::test(flavor = "multi_thread")]
async fn own_log_hit_ends_before_the_live_key_read() {
    let key = "DEEPINFRA_API_KEY";
    let live = Live::new("model_list: []\n", &[(key, "sk-test")], &[key]);
    let response = r#"{"request_id":"rerank-fixture","scores":[0.75,0.25],"input_tokens":3}"#;
    let upstream = live.upstream("DEEPINFRA_API_BASE", response).await;
    cache_locally(&live.state, false);
    let logged = record_own(&live.state);
    let mut direct = DirectRerank::from_server(&live.state);
    direct.clock = Arc::new(ReadClock(Arc::clone(&live.recording)));
    let body = r#"{"model":"deepinfra/rerank-model","query":"q","documents":["a","b"]}"#;
    let args = rerank_args(&serde_json::from_str(body).unwrap()).unwrap();
    let data = serde_json::from_str(body).unwrap();
    let cache = ResponseCacheStep::new(&live.state).unwrap();
    let attempt = || {
        cache.begin(AttemptInput {
            call_type: CachingSupportedCallType::Arerank,
            target: CallTarget::Direct { model: &args.model },
            data: &data,
            logging: None,
        })
    };
    direct.attempt(args.clone(), None, attempt()).await.unwrap();
    cache_written(&live.state).await;
    capture(upstream).await.unwrap();
    live.recording.reads.lock().unwrap().clear();
    let hit_attempt = attempt();
    let replay = direct.attempt(args, None, hit_attempt).await.unwrap();
    drain_tasks(&live.state).await;
    let successes = logged.successes();
    let (hit, _) = hit_and_miss(&successes);
    assert_eq!(hit.response_time, Decimal::ZERO);
    assert!(live.reads().iter().any(|name| name == key));
    let Some(Json::Number(millis)) = replay.hidden_params.get("_response_ms") else {
        panic!("missing response window");
    };
    assert_eq!(
        millis.to_string().parse::<Decimal>().unwrap(),
        Decimal::from(100_000_u32)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn own_log_hit_without_a_provider_logs_failure() {
    let upstream = serve(reply("200 OK", &HEADERS, BILLED), Duration::ZERO).unwrap();
    let (state, body) = cache_request(upstream.address, false, "unregistered-ranker");
    cache_locally(&state, false);
    let logged = record_own(&state);
    let app = routes(&state, None).layer(Extension(master_caller()));
    let miss = app
        .clone()
        .oneshot(request(PATH, &body, Some(CALL_ID)))
        .await
        .unwrap();
    assert_eq!(miss.status(), StatusCode::OK);
    capture(upstream).await.unwrap();
    cache_written(&state).await;
    let bare = body.replace(r#","custom_llm_provider":"cohere""#, "");
    let replay = app
        .oneshot(request(PATH, &bare, Some(HIT_ID)))
        .await
        .unwrap();
    assert_eq!(replay.status(), StatusCode::BAD_REQUEST);
    drain_tasks(&state).await;
    assert_eq!(logged.successes().len(), 1);
    let failures = logged.failures();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].call_id.as_deref(), Some(HIT_ID));
}

struct CachedRank(AtomicBool);

#[async_trait]
impl ReplacedRead for CachedRank {
    async fn read(&self, _key: &str, _max_age: Option<i64>) -> Option<CacheValue> {
        self.0.store(true, Ordering::Relaxed);
        Some(serde_json::from_str(r#"{"id":"cached","results":[]}"#).unwrap())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn own_log_cached_lookup_failure_masks_query_credentials() {
    let state = server("model_list: []\n");
    cache_locally(&state, false);
    let cached = Arc::new(CachedRank(AtomicBool::new(false)));
    let reader: Arc<dyn ReplacedRead> = Arc::<CachedRank>::clone(&cached);
    state
        .shared
        .response_cache
        .replace_read(Arc::downgrade(&reader));
    let logged = record_own(&state);
    let app = routes(&state, None).layer(Extension(master_caller()));
    let body = r#"{"model":"unregistered-ranker","query":"q","documents":["a","b"],"api_base":"https://rank.invalid/v1?key=fixture-credential"}"#;
    let replay = app
        .oneshot(request(PATH, body, Some(HIT_ID)))
        .await
        .unwrap();
    assert!(cached.0.load(Ordering::Relaxed));
    assert_eq!(replay.status(), StatusCode::BAD_REQUEST);
    drain_tasks(&state).await;
    assert!(logged.successes().is_empty());
    let failures = logged.failures();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].call_id.as_deref(), Some(HIT_ID));
    assert_eq!(failures[0].api_base, "https://rank.invalid/v1?key=*****");
}
