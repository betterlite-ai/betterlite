mod cache_hits;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::Extension;
use axum::http::StatusCode;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_MASTER_KEY_ALIAS;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_sdk::call_wrapper::ports::WrapperClock;
use betterlite_secret_managers::secret_lookup::live::fake::RecordingReader;
use betterlite_server_base::auth_context::testing::master_caller;
use chrono::{DateTime, FixedOffset};
use rstest::rstest;
use rust_decimal::Decimal;
use tower::ServiceExt as _;

use super::handler_hooks::gateway;
use super::hosted::{UPSTREAM, server};
use super::live_identity::reader_state;
use super::{PATH, request};
use crate::api::rerank_routes::RerankRouter as _;
use crate::api::rerank_routes::direct::DirectRerank;
use crate::api::rerank_routes::handler::rerank_args;
use crate::api::rerank_routes::routes;
use crate::app::inference::attempt_logging::own_call::tests::{
    OwnLog, cache_locally, cache_written, hit_and_miss, record_own, said,
};
use crate::app::inference::evals::tests::capture;
use crate::routes::chat::call_hooks::tests::{drain_tasks, exchanged};
use crate::routes::rerank::routes as routed_routes;
use crate::state::ServerState;

const CALL_ID: &str = "rerank-call";
const HIT_ID: &str = "rerank-hit";
const HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];
// cohere prices the search unit it bills, so a miss costs something and a hit nothing
const BILLED: &str = r#"{"id":"provider-id","results":[{"index":1,"relevance_score":0.2,"document":{"text":"b"}},{"index":0,"relevance_score":0.9}],"meta":{"billed_units":{"search_units":1}},"usage":{"total_tokens":5}}"#;

#[tokio::test]
async fn own_log_a_routed_rerank_logs_once_with_the_call_id_deployment_and_key_hash() {
    let upstream = serve(reply("200 OK", &HEADERS, UPSTREAM), Duration::ZERO).unwrap();
    let (app, state, _test) = gateway(upstream.address);
    let logged = record_own(&state);
    let body = r#"{"model":"rank","query":"q","documents":["a","b"]}"#;
    let exchange = exchanged(app, request(PATH, body, Some(CALL_ID)), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    drain_tasks(&state).await;
    let successes = logged.successes();
    assert_eq!(successes.len(), 1);
    assert_eq!(successes[0].call_id.as_deref(), Some(CALL_ID));
    assert_eq!(successes[0].call_type, "arerank");
    assert_eq!(successes[0].model_id.as_deref(), Some("rank-one"));
    let hash = successes[0].key_hash.as_deref();
    assert_eq!(hash, Some(LITELLM_PROXY_MASTER_KEY_ALIAS));
    assert!(logged.failures().is_empty());
}

// no model_list, so litellm.arerank runs on the request's model string and its @client still builds the object
#[tokio::test]
async fn own_log_a_direct_rerank_logs_once_with_the_call_id() {
    let upstream = serve(reply("200 OK", &HEADERS, UPSTREAM), Duration::ZERO).unwrap();
    let base = format!("http://{}/v1/rerank", upstream.address);
    let body = format!(
        r#"{{"model":"hosted_vllm/rerank-model","query":"q","documents":["a","b"],"api_base":"{base}"}}"#
    );
    let state = server("model_list: []\n");
    let logged = record_own(&state);
    let app = routes(&state, None).layer(Extension(master_caller()));
    let exchange = exchanged(app, request(PATH, &body, Some(CALL_ID)), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    drain_tasks(&state).await;
    let successes = logged.successes();
    assert_eq!(successes.len(), 1);
    assert_eq!(successes[0].call_id.as_deref(), Some(CALL_ID));
    assert_eq!(successes[0].call_type, "arerank");
    assert!(logged.failures().is_empty());
}

// the same rerank twice with the local cache on: the miss logs once with its input, model, timing and deployment, the hit logs on its own id at no cost
#[rstest]
#[case::direct(false, "cohere/rerank-english-v3.0", "cohere", None)]
#[case::unprefixed(false, "rerank-english-v3.0", "cohere", None)]
#[case::routed(true, "hosted_vllm/test-rerank", "hosted_vllm", Some("rank-one"))]
#[tokio::test(flavor = "multi_thread")]
async fn own_log_a_cached_rerank_logs_the_miss_once_and_its_hit_at_no_cost(
    #[case] routed: bool,
    #[case] model: &str,
    #[case] provider: &str,
    #[case] model_id: Option<&str>,
) {
    let upstream = serve(reply("200 OK", &HEADERS, BILLED), Duration::ZERO).unwrap();
    let (state, body) = cache_request(upstream.address, routed, model);
    cache_locally(&state, routed);
    let app = if routed {
        routed_routes(&state).layer(Extension(master_caller()))
    } else {
        routes(&state, None).layer(Extension(master_caller()))
    };
    let logged = record_own(&state);
    let missed = app
        .clone()
        .oneshot(request(PATH, &body, Some(CALL_ID)))
        .await
        .unwrap();
    assert_eq!(missed.status(), StatusCode::OK);
    let stamped = missed.headers();
    let served_base = format!("http://{}", upstream.address);
    let base_header = stamped.get("x-litellm-model-api-base").unwrap();
    let api_base = base_header.to_str().unwrap();
    assert!(api_base.starts_with(&served_base), "{api_base}");
    let id = stamped.get("x-litellm-model-id");
    assert_eq!(id.map(|value| value.to_str().unwrap()), model_id);
    cache_written(&state).await;
    let exchange = exchanged(app, request(PATH, &body, Some(HIT_ID)), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    assert!(exchange.headers.contains_key("x-litellm-cache-key"));
    drain_tasks(&state).await;
    assert_cached(&logged, model, provider, routed);
}

fn cache_request(address: SocketAddr, routed: bool, model: &str) -> (Arc<ServerState>, String) {
    let base = format!("http://{address}/v1/rerank");
    if routed {
        let (_app, state, _test) = gateway(address);
        (
            state,
            r#"{"model":"rank","query":"q","documents":["a","b"]}"#.to_owned(),
        )
    } else {
        // a bare model names its provider in the body, and the hit logs the provider get_llm_provider reads from it
        let named = if model.contains('/') {
            ""
        } else {
            r#","custom_llm_provider":"cohere""#
        };
        let direct = format!(
            r#"{{"model":"{model}","query":"q","documents":["a","b"],"api_key":"sk-test","api_base":"{base}"{named}}}"#
        );
        (server("model_list: []\n"), direct)
    }
}

fn assert_cached(logged: &OwnLog, model: &str, provider: &str, routed: bool) {
    let successes = logged.successes();
    let (hit, miss) = hit_and_miss(&successes);
    assert_eq!(miss.call_id.as_deref(), Some(CALL_ID));
    assert_eq!(miss.messages, said("q"));
    assert_eq!(miss.model_name.as_deref(), Some(model));
    assert!(miss.overhead.is_some());
    assert!(miss.response_time > Decimal::ZERO);
    // the hosted_vllm deployment has no price, so only the cohere miss costs anything
    assert_eq!(miss.cost > Decimal::ZERO, !routed, "{}", miss.cost);
    assert_eq!(hit.call_id.as_deref(), Some(HIT_ID));
    assert_eq!(hit.call_type, "arerank");
    assert_eq!(hit.cost, Decimal::ZERO);
    assert_eq!(hit.provider.as_deref(), Some(provider));
    assert_eq!(hit.params_provider.as_deref(), Some(provider));
    // the cache read stands in for the provider call, so the hit's overhead is its window less that read
    assert!(hit.overhead.is_some());
    assert!(logged.failures().is_empty());
}

// get_api_base reads the call's own deepinfra/ model, so the base DEEPINFRA_API_BASE names is stamped with no api_base in the call
#[tokio::test]
async fn own_log_a_deepinfra_rerank_stamps_the_base_its_environment_names() {
    let reply_body = r#"{"request_id":"rerank-fixture","scores":[0.75,0.25],"input_tokens":3}"#;
    let upstream = serve(reply("200 OK", &HEADERS, reply_body), Duration::ZERO).unwrap();
    let served_base = format!("http://{}", upstream.address);
    let source = format!(
        "environment_variables:\n  DEEPINFRA_API_BASE: {served_base}\n  DEEPINFRA_API_KEY: sk-test\nmodel_list: []\n"
    );
    let state = server(&source);
    let app = routes(&state, None).layer(Extension(master_caller()));
    let body = r#"{"model":"deepinfra/rerank-model","query":"q","documents":["a","b"]}"#;
    let exchange = exchanged(app, request(PATH, body, Some(CALL_ID)), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    let stamped = exchange.headers.get("x-litellm-model-api-base");
    let api_base = stamped.map(|value| value.to_str().unwrap());
    assert_eq!(api_base, Some(served_base.as_str()));
}

// get_llm_provider keeps a namespaced model whole when the call names its provider, so the hit logs the model the miss did
#[tokio::test(flavor = "multi_thread")]
async fn own_log_a_cached_namespaced_rerank_hit_logs_the_whole_model() {
    let reply_body = r#"{"request_id":"rerank-fixture","scores":[0.75,0.25],"input_tokens":3}"#;
    let upstream = serve(reply("200 OK", &HEADERS, reply_body), Duration::ZERO).unwrap();
    let source = format!(
        "environment_variables:\n  DEEPINFRA_API_BASE: http://{}\n  DEEPINFRA_API_KEY: sk-test\nmodel_list: []\n",
        upstream.address
    );
    let state = server(&source);
    cache_locally(&state, false);
    let app = routes(&state, None).layer(Extension(master_caller()));
    let logged = record_own(&state);
    let body = r#"{"model":"BAAI/bge-reranker-v2-m3","custom_llm_provider":"deepinfra","query":"q","documents":["a","b"]}"#;
    let missed = app
        .clone()
        .oneshot(request(PATH, body, Some(CALL_ID)))
        .await
        .unwrap();
    assert_eq!(missed.status(), StatusCode::OK);
    cache_written(&state).await;
    let exchange = exchanged(app, request(PATH, body, Some(HIT_ID)), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    drain_tasks(&state).await;
    let successes = logged.successes();
    let (hit, miss) = hit_and_miss(&successes);
    assert_eq!(hit.provider.as_deref(), Some("deepinfra"));
    assert!(
        hit.model.contains("BAAI/bge-reranker-v2-m3"),
        "{}",
        hit.model
    );
    assert_eq!(hit.model, miss.model);
}

// every manager read moves the clock a hundred seconds, so the call's window shows where the credential lookup fell
struct ReadClock(Arc<RecordingReader>);

impl WrapperClock for ReadClock {
    fn now(&self) -> DateTime<FixedOffset> {
        let seconds = i64::try_from(self.monotonic().as_secs()).unwrap();
        let stamp = seconds.checked_add(1_800_000_000_i64).unwrap();
        DateTime::from_timestamp(stamp, 0_u32)
            .unwrap()
            .fixed_offset()
    }

    fn monotonic(&self) -> Duration {
        let reads = u64::try_from(self.0.reads.lock().unwrap().len()).unwrap();
        Duration::from_secs(reads.checked_mul(100_u64).unwrap())
    }
}

// track_llm_api_timing times the HTTP post alone, so the COHERE_API_KEY lookup before it counts as overhead
#[tokio::test(flavor = "multi_thread")]
async fn own_log_a_credential_read_counts_as_overhead() {
    let upstream = serve(reply("200 OK", &HEADERS, BILLED), Duration::ZERO).unwrap();
    let recording = Arc::new(RecordingReader::default());
    recording
        .answers
        .lock()
        .unwrap()
        .insert("COHERE_API_KEY".to_owned(), "sk-test".to_owned());
    let state = reader_state(&recording, Some(vec!["COHERE_API_KEY".to_owned()]));
    let logged = record_own(&state);
    let body = format!(
        r#"{{"model":"cohere/rerank-english-v3.0","query":"q","documents":["a","b"],"api_base":"http://{}/v1/rerank"}}"#,
        upstream.address
    );
    let mut direct = DirectRerank::from_server(&state);
    direct.clock = Arc::new(ReadClock(Arc::clone(&recording)));
    let args = rerank_args(&serde_json::from_str(&body).unwrap()).unwrap();
    direct.arerank(args).await.map(|_answer| ()).unwrap();
    drain_tasks(&state).await;
    assert_eq!(*recording.reads.lock().unwrap(), ["COHERE_API_KEY"]);
    let successes = logged.successes();
    assert_eq!(successes.len(), 1);
    assert_eq!(successes[0].overhead, Some(Decimal::from(100_000_u32)));
    capture(upstream).await.unwrap();
}
