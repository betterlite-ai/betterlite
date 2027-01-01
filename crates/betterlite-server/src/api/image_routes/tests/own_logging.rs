use std::sync::Arc;

use axum::Extension;
use axum::body::Body;
use axum::http::Request;
use axum::http::header::{HeaderName, HeaderValue};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve_each;
use betterlite_models::key_digest::hashing::hash_token;
use betterlite_server_base::auth_context::testing::caller_through_key_stage;
use rust_decimal::Decimal;

use super::router_calls::Setup::Routing;
use super::router_calls::{fixture, generate, replies, send};
use super::{ANSWER, generation_request, mount, state_for};
use crate::app::inference::attempt_logging::own_call::tests::{record_own, said};
use crate::routes::chat::call_hooks::tests::drain_tasks;

const CALL_ID: &str = "image-call";
const HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];

// the generation a keyed caller sends under its own call id
fn keyed(mut request: Request<Body>) -> Request<Body> {
    request.headers_mut().insert(
        HeaderName::from_static("x-litellm-call-id"),
        HeaderValue::from_static(CALL_ID),
    );
    let caller = caller_through_key_stage(r#"{"api_key":"sk-virtual"}"#);
    request.extensions_mut().insert(caller);
    request
}

#[tokio::test]
async fn own_log_a_routed_generation_logs_once_with_the_call_id_deployment_key_hash_and_cost() {
    let upstream = serve_each(vec![reply("200 OK", &HEADERS, ANSWER)]).unwrap();
    let fixture = fixture(upstream.address, Routing("num_retries: 0"));
    let logged = record_own(&fixture.server);
    let result = send(&fixture, keyed(generate())).await;
    assert_eq!(result.status, 200, "{:?}", result.body);
    drain_tasks(&fixture.server).await;
    let successes = logged.successes();
    assert_eq!(successes.len(), 1);
    let event = &successes[0];
    assert_eq!(event.call_id.as_deref(), Some(CALL_ID));
    assert_eq!(event.call_type, "aimage_generation");
    assert_eq!(event.model_id.as_deref(), Some("picked"));
    assert_eq!(event.key_hash, Some(hash_token("sk-virtual")));
    assert!(event.cost > Decimal::ZERO, "{}", event.cost);
    assert_eq!(event.messages, said("paint"));
    assert!(logged.failures().is_empty());
}

// each router attempt gets a fresh object, and both keep the request's call id
#[tokio::test]
async fn own_log_a_retried_generation_logs_one_failure_and_one_success_under_the_call_id() {
    let upstream = serve_each(replies()).unwrap();
    let fixture = fixture(upstream.address, Routing("num_retries: 1"));
    let logged = record_own(&fixture.server);
    let result = send(&fixture, keyed(generate())).await;
    assert_eq!(result.status, 200, "{:?}", result.body);
    drain_tasks(&fixture.server).await;
    let failures = logged.failures();
    let successes = logged.successes();
    assert_eq!(failures.len(), 1);
    assert_eq!(successes.len(), 1);
    assert_eq!(failures[0].call_id.as_deref(), Some(CALL_ID));
    assert_eq!(failures[0].model_id.as_deref(), Some("picked"));
    assert_eq!(successes[0].call_id.as_deref(), Some(CALL_ID));
    assert_eq!(successes[0].model_id.as_deref(), Some("picked"));
    assert_eq!(upstream.finish().unwrap().len(), 2);
}

#[tokio::test]
async fn own_log_a_generation_without_a_router_logs_once_under_the_call_id() {
    let upstream = serve_each(vec![reply("200 OK", &HEADERS, ANSWER)]).unwrap();
    let mut fixture = fixture(upstream.address, Routing("num_retries: 0"));
    let server = state_for(&fixture.server.config);
    assert!(server.shared.router.get().is_none());
    let logged = record_own(&server);
    fixture.router = mount(Arc::clone(&fixture.state)).layer(Extension(Arc::clone(&server)));
    let data = format!(
        r#"{{"model":"openai/dall-e-3","prompt":"paint","api_key":"direct","api_base":"http://{}/v1"}}"#,
        upstream.address
    );
    let request = generation_request("/images/generations", &data);
    let result = send(&fixture, keyed(request)).await;
    assert_eq!(result.status, 200, "{:?}", result.body);
    drain_tasks(&server).await;
    let successes = logged.successes();
    assert_eq!(successes.len(), 1);
    assert_eq!(successes[0].call_id.as_deref(), Some(CALL_ID));
    assert_eq!(successes[0].call_type, "aimage_generation");
    assert_eq!(successes[0].key_hash, Some(hash_token("sk-virtual")));
    assert!(logged.failures().is_empty());
}

// function_setup builds the object before get_llm_provider runs, so a model no provider serves still logs its failure
#[tokio::test]
async fn own_log_a_direct_generation_no_provider_serves_logs_one_failure() {
    let upstream = serve_each(vec![reply("200 OK", &HEADERS, ANSWER)]).unwrap();
    let mut fixture = fixture(upstream.address, Routing("num_retries: 0"));
    let server = state_for(&fixture.server.config);
    let logged = record_own(&server);
    fixture.router = mount(Arc::clone(&fixture.state)).layer(Extension(Arc::clone(&server)));
    let data = r#"{"model":"mystery-image-model","prompt":"paint","api_key":"direct"}"#;
    let request = generation_request("/images/generations", data);
    let result = send(&fixture, keyed(request)).await;
    assert_ne!(result.status, 200, "{:?}", result.body);
    drain_tasks(&server).await;
    let failures = logged.failures();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].call_id.as_deref(), Some(CALL_ID));
    assert_eq!(failures[0].call_type, "aimage_generation");
    assert_eq!(failures[0].key_hash, Some(hash_token("sk-virtual")));
    assert_eq!(failures[0].messages, said("paint"));
    assert!(logged.successes().is_empty());
}
