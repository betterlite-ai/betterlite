use std::time::Duration;

use axum::extract::Extension;
use axum::http::StatusCode;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_MASTER_KEY_ALIAS;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_server_base::auth_context::testing::master_caller;
use rstest::rstest;
use rust_decimal::Decimal;
use tower::ServiceExt as _;

use super::handler_hooks::gateway;
use super::hosted::{UPSTREAM, server};
use super::{PATH, request};
use crate::api::rerank_routes::routes;
use crate::app::inference::attempt_logging::own_call::tests::{OwnEvent, record_own, said};
use crate::cache_settings_update::manager::{CacheParams, CacheReinit as _};
use crate::routes::chat::call_hooks::tests::{drain_tasks, exchanged};
use crate::routes::rerank::routes as routed_routes;

const CALL_ID: &str = "rerank-call";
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

// the same rerank twice with the local cache on: the miss logs once with its input, model and timing, the hit logs at no cost
#[rstest]
#[case::direct(false, "cohere/rerank-english-v3.0")]
#[case::routed(true, "hosted_vllm/test-rerank")]
#[tokio::test(flavor = "multi_thread")]
async fn own_log_a_cached_rerank_logs_the_miss_once_and_its_hit_at_no_cost(
    #[case] routed: bool,
    #[case] model: &str,
) {
    let upstream = serve(reply("200 OK", &HEADERS, BILLED), Duration::ZERO).unwrap();
    let base = format!("http://{}/v1/rerank", upstream.address);
    let (state, body) = if routed {
        let (_app, state, _test) = gateway(upstream.address);
        (
            state,
            r#"{"model":"rank","query":"q","documents":["a","b"]}"#.to_owned(),
        )
    } else {
        let direct = format!(
            r#"{{"model":"cohere/rerank-english-v3.0","query":"q","documents":["a","b"],"api_key":"sk-test","api_base":"{base}"}}"#
        );
        (server("model_list: []\n"), direct)
    };
    let params: CacheParams = serde_json::from_str(r#"{"type":"local"}"#).unwrap();
    state.shared.cache_reinit.init_cache(&params).unwrap();
    let app = if routed {
        let router = &state.shared.router;
        let installed =
            router.install_from_config(&state.config, true, RouterConstruction::default());
        assert!(installed.unwrap());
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
    let writes = &state.shared.cache_writes.tasks;
    writes.close();
    writes.wait().await;
    writes.reopen();
    let exchange = exchanged(app, request(PATH, &body, Some(CALL_ID)), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    assert!(exchange.headers.contains_key("x-litellm-cache-key"));
    drain_tasks(&state).await;
    let successes = logged.successes();
    let (hits, misses): (Vec<&OwnEvent>, Vec<&OwnEvent>) = successes
        .iter()
        .partition(|event| event.cache_hit == Some(true));
    let ([hit], [miss]) = (hits.as_slice(), misses.as_slice()) else {
        panic!(
            "expected one miss and one hit, got {} and {}",
            misses.len(),
            hits.len()
        );
    };
    assert_eq!(miss.call_id.as_deref(), Some(CALL_ID));
    assert_eq!(miss.messages, said("q"));
    assert_eq!(miss.model_name.as_deref(), Some(model));
    assert!(miss.overhead);
    assert!(miss.response_time > Decimal::ZERO);
    // the hosted_vllm deployment has no price, so only the cohere miss costs anything
    assert_eq!(miss.cost > Decimal::ZERO, !routed, "{}", miss.cost);
    assert_eq!(hit.call_id.as_deref(), Some(CALL_ID));
    assert_eq!(hit.call_type, "arerank");
    assert_eq!(hit.cost, Decimal::ZERO);
    assert!(logged.failures().is_empty());
}
