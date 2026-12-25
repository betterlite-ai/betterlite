use betterlite_models::decisions::Json;
use betterlite_vertex::token_cache::error::CredentialCacheError;

use crate::passthrough::websocket::WebSocketState;
use crate::passthrough_openai_routes::testing::SocketEvent;
use crate::passthrough_openai_routes::tests::testing::user_key;
use crate::passthrough_vertex_live::registration::live_args;
use crate::passthrough_vertex_live::{UNCONFIGURED_CLOSE_REASON, vertex_live_route};
use crate::vertex_passthrough_auth::tests::support::capture_logs;

use super::support::{Setup, TOKEN, connected, harness, record, setup, socket};

const CREDENTIAL_TEXT: &str = "credential-file-secret-path";

fn failing_setup() -> Setup {
    let mut given = setup(&[]);
    given.router.default_vertex_config = Some(record(
        Some("p"),
        Some("us-central1"),
        Some(Json::Text(CREDENTIAL_TEXT.to_owned())),
    ));
    given.loads = vec![Err(CredentialCacheError::MissingCredentials)];
    given
}

#[tokio::test]
async fn auth_failure_runs_the_hook_once_and_closes_with_the_reason() {
    let live = harness(failing_setup());
    let client = connected();
    let key = user_key().expect("the test key builds");
    vertex_live_route(&live.deps, &live_args(""), &client, &key)
        .await
        .expect("an auth failure is handled inside the route");
    assert_eq!(
        live.failures.texts(),
        vec![CredentialCacheError::MissingCredentials.to_string()]
    );
    assert_eq!(
        client.events(),
        vec![
            SocketEvent::Accepted(None),
            SocketEvent::Closed {
                code: 1011,
                reason: UNCONFIGURED_CLOSE_REASON.to_owned(),
            },
        ]
    );
    assert!(live.relay.calls().is_empty());
}

#[tokio::test]
async fn auth_failure_skips_the_close_once_the_client_is_gone() {
    let live = harness(failing_setup());
    let client = socket(&[], WebSocketState::Disconnected);
    let key = user_key().expect("the test key builds");
    vertex_live_route(&live.deps, &live_args(""), &client, &key)
        .await
        .expect("an auth failure is handled inside the route");
    assert_eq!(live.failures.texts().len(), 1);
    assert_eq!(client.events(), vec![SocketEvent::Accepted(None)]);
    assert!(live.relay.calls().is_empty());
}

#[tokio::test]
async fn auth_failure_covers_a_credential_value_of_the_wrong_type() {
    let mut given = setup(&[]);
    given.router.default_vertex_config = Some(record(
        Some("p"),
        Some("us-central1"),
        Some(Json::Bool(true)),
    ));
    let live = harness(given);
    let client = connected();
    let key = user_key().expect("the test key builds");
    vertex_live_route(&live.deps, &live_args(""), &client, &key)
        .await
        .expect("an auth failure is handled inside the route");
    assert_eq!(live.failures.texts().len(), 1);
    assert_eq!(live.executor.load_calls(), 0);
    assert_eq!(client.events().len(), 2);
    assert!(live.relay.calls().is_empty());
}

#[tokio::test]
async fn auth_failure_logs_carry_no_credential_or_token() {
    let (logs, _guard) = capture_logs();
    let failing = harness(failing_setup());
    let key = user_key().expect("the test key builds");
    vertex_live_route(&failing.deps, &live_args(""), &connected(), &key)
        .await
        .expect("an auth failure is handled inside the route");
    let relaying = harness(setup(&[]));
    vertex_live_route(
        &relaying.deps,
        &live_args("vertex_project=p"),
        &connected(),
        &key,
    )
    .await
    .expect("the route relays");
    let text = logs.text();
    assert!(text.contains("Failed to prepare Vertex AI credentials for live passthrough"));
    assert!(!text.contains(CREDENTIAL_TEXT));
    assert!(!text.contains(TOKEN));
}
