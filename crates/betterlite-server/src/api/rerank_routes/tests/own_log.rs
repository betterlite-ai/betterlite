use std::time::Duration;

use axum::extract::Extension;
use axum::http::StatusCode;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_MASTER_KEY_ALIAS;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_server_base::auth_context::testing::master_caller;

use super::handler_hooks::gateway;
use super::hosted::{UPSTREAM, server};
use super::{PATH, request};
use crate::api::rerank_routes::routes;
use crate::app::inference::attempt_logging::own_call::tests::record_own;
use crate::routes::chat::call_hooks::tests::{drain_tasks, exchanged};

const CALL_ID: &str = "rerank-call";
const HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];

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
