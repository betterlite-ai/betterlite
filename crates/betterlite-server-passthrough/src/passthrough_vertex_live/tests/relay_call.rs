use std::sync::Arc;

use crate::passthrough::websocket::WebSocketState;
use crate::passthrough_openai_routes::testing::SocketEvent;
use crate::passthrough_openai_routes::tests::testing::user_key;
use crate::passthrough_vertex_live::registration::live_args;
use crate::passthrough_vertex_live::{LIVE_ENDPOINT, LiveModelPort, vertex_live_route};
use crate::vertex_passthrough_auth::tests::support::loaded;

use super::support::{
    BIDI, TOKEN, bundled, deployment, harness, models, only_call, prefix_providers, setup, socket,
};

#[tokio::test]
async fn relay_call_carries_the_fixed_live_arguments() {
    let live = harness(setup(&[]));
    let client = socket(
        &[("x-goog-api-client", "genai-js/1.0")],
        WebSocketState::Connected,
    );
    let key = user_key().expect("the test key builds");
    vertex_live_route(&live.deps, &live_args("vertex_project=p"), &client, &key)
        .await
        .expect("the route relays");
    let call = only_call(&live.relay);
    assert_eq!(
        call.target,
        format!("wss://us-central1-aiplatform.googleapis.com{BIDI}")
    );
    assert!(!call.forward_headers);
    assert!(!call.accept_websocket);
    assert_eq!(call.endpoint.as_deref(), Some(LIVE_ENDPOINT));
    assert!(call.cost_per_request.is_none());
    assert_eq!(
        call.custom_headers
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        vec![
            "Authorization",
            "Content-Type",
            "x-goog-user-project",
            "x-goog-api-client"
        ]
    );
    assert_eq!(client.events(), vec![SocketEvent::Accepted(None)]);
}

#[tokio::test]
async fn relay_call_carries_the_token_and_the_setup_rewriter() {
    let live = harness(setup(&[]));
    let key = user_key().expect("the test key builds");
    let client = socket(&[], WebSocketState::Connected);
    vertex_live_route(&live.deps, &live_args("vertex_project=p"), &client, &key)
        .await
        .expect("the route relays");
    let call = only_call(&live.relay);
    assert_eq!(
        call.custom_headers.get("Authorization").map(String::as_str),
        Some(format!("Bearer {TOKEN}").as_str())
    );
    let rewriter = call
        .setup_model_rewriter
        .expect("the Live relay always carries the setup rewriter");
    assert_eq!(
        rewriter("models/gemini-live-2.5-flash"),
        "projects/p/locations/us-central1/publishers/google/models/gemini-live-2.5-flash"
    );
}

#[tokio::test]
async fn relay_call_rewriter_uses_the_token_project_and_the_model_region() {
    let mut given = setup(&[]);
    given.catalog = bundled();
    given.loads = vec![Ok(loaded(TOKEN, Some("credential-project")))];
    let alias: Arc<dyn LiveModelPort> = models(vec![deployment(
        "live-alias",
        Some("vertex_ai/gemini-live-2.5-flash"),
    )]);
    given.models = Some(alias);
    given.router.resolve_provider = prefix_providers();
    let live = harness(given);
    let key = user_key().expect("the test key builds");
    let client = socket(&[], WebSocketState::Connected);
    let query = live_args("model=qwen/qwen3-235b-a22b-instruct-2507-maas");
    vertex_live_route(&live.deps, &query, &client, &key)
        .await
        .expect("the route relays");
    let call = only_call(&live.relay);
    let rewriter = call
        .setup_model_rewriter
        .expect("the Live relay always carries the setup rewriter");
    assert_eq!(
        rewriter("live-alias"),
        "projects/credential-project/locations/global/publishers/google/models/gemini-live-2.5-flash"
    );
}

#[tokio::test]
async fn relay_call_accepts_before_any_credential_work() {
    let mut given = setup(&[]);
    given.loads = Vec::new();
    let live = harness(given);
    let client = socket(&[], WebSocketState::Connected);
    let key = user_key().expect("the test key builds");
    vertex_live_route(&live.deps, &live_args("vertex_project=p"), &client, &key)
        .await
        .expect("an auth failure is handled inside the route");
    let events = client.events();
    assert_eq!(events.first(), Some(&SocketEvent::Accepted(None)));
    assert_eq!(
        events
            .iter()
            .filter(|event| **event == SocketEvent::Accepted(None))
            .count(),
        1
    );
    assert_eq!(live.executor.load_calls(), 1);
}
