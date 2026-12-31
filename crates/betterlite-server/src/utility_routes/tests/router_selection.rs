use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_config::types::Config;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use tower::ServiceExt as _;

use super::super::{TokenCountResponse, routes};
use super::{config, counted, message, request, state_for, token_counter};
use crate::app::inference::router_calls::realtime_executors::tests::{add_live, configured};
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_completion::tests::install_router;
use crate::state::ServerState;

pub(crate) fn routed(config: &Config) -> Arc<ServerState> {
    let state = state_for(config);
    assert!(install_router(&state, false));
    router_calls(&state).unwrap();
    state
}

#[tokio::test]
async fn router_counts_live_deployment_with_its_own_key() {
    let upstream = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            r#"{"input_tokens":37}"#,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let state = configured("127.0.0.1:1".parse().unwrap());
    add_live(&state, upstream.address, "openai/gpt-4o");
    let mut held = request("fresh");
    held.messages = Some(vec![message("user", "hello")]);
    let local = counted(&state, &held).await;
    assert_eq!(local.model_used, "gpt-4o");
    let result = token_counter(&state, &held, true).await.unwrap();
    assert_eq!(result.total_tokens, 37);
    assert_eq!(result.request_model, "fresh");
    assert_eq!(result.model_used, "gpt-4o");
    assert_eq!(result.tokenizer_type, "openai_api");
    assert!(upstream.finish().unwrap().head.contains("Bearer live-key"));
}

#[tokio::test]
async fn router_missing_deployment_counts_the_request_model() {
    let state = configured("127.0.0.1:1".parse().unwrap());
    let mut held = request("gpt-4");
    held.prompt = Some(String::from("hello world"));
    let result = token_counter(&state, &held, true).await.unwrap();
    assert_eq!(result.request_model, "gpt-4");
    assert_eq!(result.model_used, "gpt-4");
    assert_eq!(result.tokenizer_type, "openai_tokenizer");
    assert!(result.total_tokens > 0);
}

#[tokio::test]
async fn router_named_credentials_fill_only_missing_fields() {
    let upstream = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            r#"{"input_tokens":42}"#,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let state = routed(&config(&format!(
        "model_list:
  - model_name: named
    litellm_params:
      model: openai/gpt-4o
      api_base: http://{}
      litellm_credential_name: count-key
",
        upstream.address
    )));
    let item = serde_json::from_str(
        r#"{"credential_name":"count-key","credential_info":{},"credential_values":{"api_key":"late-key","api_base":"http://127.0.0.1:1"}}"#,
    ).unwrap();
    state.shared.credentials.upsert_credentials(vec![item]);
    let mut held = request("named");
    held.messages = Some(vec![message("user", "hello")]);
    let result = token_counter(&state, &held, true).await.unwrap();
    assert_eq!(result.total_tokens, 42);
    assert!(upstream.finish().unwrap().head.contains("Bearer late-key"));
}

#[tokio::test]
async fn router_absent_counts_locally_even_for_a_configured_group() {
    let state = state_for(&config(
        "model_list:\n  - model_name: group\n    litellm_params:\n      model: openai/gpt-4o\n",
    ));
    assert!(state.shared.router_calls.get().is_none());
    let app = routes().with_state(Arc::clone(&state));
    let incoming = Request::post("/utils/token_counter?call_endpoint=true")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"model":"group","prompt":"hello"}"#))
        .unwrap();
    let response = app.oneshot(incoming).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let result: TokenCountResponse = serde_json::from_slice(&bytes).unwrap();
    assert!(state.shared.router.get().is_none());
    assert!(state.shared.router_calls.get().is_none());
    assert_eq!(result.model_used, "group");
    assert!(result.total_tokens > 0);
}
