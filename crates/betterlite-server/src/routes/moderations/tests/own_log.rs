use std::sync::Arc;
use std::time::Duration;

use axum::extract::Extension;
use axum::http::StatusCode;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::key_digest::hashing::hash_token;
use betterlite_server_base::auth_context::testing::caller_through_key_stage;
use futures_util::FutureExt as _;

use super::{PROVIDER_500, answer, request, routes};
use crate::app::inference::attempt_logging::own_call::tests::{OwnLog, record_own, said};
use crate::routes::chat::call_hooks::tests::{Exchanged, drain_tasks, exchanged, hooked_app};

const MODEL: &str = "openai/omni-moderation-latest";
// the booted deployment named routed gets an id, and a failed attempt is not retried
const EXTRA: &str = "    model_info: {id: guard-one}\ngeneral_settings: {master_key: oracle-master}\nrouter_settings: {num_retries: 0}\n";
const BODY: &str = r#"{"model":"routed","input":"hello"}"#;
const HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];

async fn moderated(status: &str, body: &str) -> (Exchanged, Arc<OwnLog>) {
    let upstream = serve(reply(status, &HEADERS, body), Duration::ZERO).unwrap();
    let (_app, state, _test) = hooked_app(MODEL, upstream.address, EXTRA).boxed().await;
    let logged = record_own(&state);
    let caller = caller_through_key_stage(r#"{"api_key":"sk-virtual"}"#);
    let app = routes(&state).layer(Extension(caller));
    let exchange = exchanged(app, request("/v1/moderations", BODY), upstream).await;
    drain_tasks(&state).await;
    (exchange, logged)
}

#[tokio::test]
async fn own_log_a_routed_moderation_logs_once_with_the_call_id_deployment_and_key_hash() {
    let (exchange, logged) = moderated("200 OK", &answer("0.5")).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    let successes = logged.successes();
    assert_eq!(successes.len(), 1);
    assert_eq!(successes[0].call_id.as_deref(), Some("caller-id"));
    assert_eq!(successes[0].call_type, "amoderation");
    assert_eq!(successes[0].model_id.as_deref(), Some("guard-one"));
    assert_eq!(successes[0].key_hash, Some(hash_token("sk-virtual")));
    assert_eq!(successes[0].messages, said("hello"));
    assert!(logged.failures().is_empty());
}

#[tokio::test]
async fn own_log_a_moderation_the_provider_fails_logs_one_failure_and_no_success() {
    let (exchange, logged) = moderated("500 Internal Server Error", PROVIDER_500).await;
    assert!(exchange.status.is_server_error(), "{}", exchange.body);
    let failures = logged.failures();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].call_id.as_deref(), Some("caller-id"));
    assert_eq!(failures[0].model_id.as_deref(), Some("guard-one"));
    assert_eq!(failures[0].key_hash, Some(hash_token("sk-virtual")));
    assert_eq!(failures[0].messages, said("hello"));
    assert!(logged.successes().is_empty());
}
