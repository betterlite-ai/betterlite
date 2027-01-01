use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::mpsc::sync_channel;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_config::types::Config;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use futures_util::poll;
use tokio::runtime::Builder;
use tower::ServiceExt as _;

use super::super::{TokenCountResponse, routes};
use super::{config, counted, message, request, state_for, token_counter};
use crate::app::inference::router_calls::realtime_executors::tests::{
    add_deployment, add_live, configured,
};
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

async fn post_count(state: &Arc<ServerState>, body: &'static str) -> TokenCountResponse {
    let app = routes().with_state(Arc::clone(state));
    let incoming = Request::post("/utils/token_counter?call_endpoint=true")
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap();
    let response = app.oneshot(incoming).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn router_absent_counts_locally_even_for_a_configured_group() {
    let state = state_for(&config(
        "model_list:\n  - model_name: group\n    litellm_params:\n      model: openai/gpt-4o\n",
    ));
    assert!(state.shared.router_calls.get().is_none());
    let result = post_count(&state, r#"{"model":"group","prompt":"hello"}"#).await;
    assert!(state.shared.router.get().is_none());
    assert!(state.shared.router_calls.get().is_none());
    assert_eq!(result.model_used, "group");
    assert!(result.total_tokens > 0);
}

#[test]
fn router_initialization_waits_for_a_tracked_blocking_worker() {
    let runtime = Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let state = state_for(&config(
            "model_list:\n  - model_name: group\n    litellm_params:\n      model: anthropic/claude-3\n      custom_llm_provider: mistral\n",
        ));
        assert!(install_router(&state, false));
        let tracker = &state.shared.http.tracker;
        let (release, waiting) = sync_channel(1);
        let blocker = tracker.spawn_blocking(move || waiting.recv_timeout(Duration::from_secs(10)));
        let occupied = tracker.len();
        let mut pending = Box::pin(post_count(&state, r#"{"model":"group","prompt":"hello"}"#));
        assert!(poll!(&mut pending).is_pending());
        assert!(tracker.len() > occupied);
        assert!(state.shared.router_calls.get().is_none());
        release.try_send(()).unwrap();
        blocker.await.unwrap().unwrap();
        assert_eq!(pending.await.model_used, "claude-3");
        assert!(state.shared.router_calls.get().is_some());
    });
}

fn add_partner(state: &ServerState, address: SocketAddr) {
    let key = include_str!("../provider_counter/vertex/fixtures/service_account_key.pem")
        .replace('\n', "\\n");
    let params = format!(
        r#"{{
            "model":"vertex_ai/claude-3-5-sonnet-v2@20241022","api_base":"http://{address}",
            "vertex_project":"live-project","vertex_location":"global","vertex_count_tokens_location":"europe-west1",
            "vertex_credentials":{{"type":"service_account","project_id":"live-project",
              "private_key_id":"key-id","private_key":"{key}","client_email":"sa@live-project.iam.gserviceaccount.com","universe_domain":"oracle.example"}}
        }}"#
    );
    add_deployment(state, serde_json::from_str(&params).unwrap());
}

#[tokio::test]
async fn router_live_vertex_partner_uses_its_count_location() {
    let upstream = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            r#"{"input_tokens":11}"#,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let mut initial = config(
        "model_list:\n  - model_name: group\n    litellm_params:\n      model: openai/gpt-4o\n",
    );
    initial.sections.vertex_credential_sources.credentials =
        Some(ConfiguredCredentials::from_text("global.json".to_owned()).unwrap());
    let state = state_for(&initial);
    assert!(install_router(&state, false));
    add_partner(&state, upstream.address);
    assert!(state.shared.router_calls.get().is_none());
    let body = r#"{"model":"fresh","messages":[{"role":"user","content":"hello"}]}"#;
    let result = post_count(&state, body).await;
    assert_eq!(result.total_tokens, 11);
    let received = upstream.finish().unwrap();
    assert!(
        received
            .line
            .contains("/live-project/locations/europe-west1/")
    );
    assert!(
        received
            .head
            .to_lowercase()
            .contains("authorization: bearer ey")
    );
}
