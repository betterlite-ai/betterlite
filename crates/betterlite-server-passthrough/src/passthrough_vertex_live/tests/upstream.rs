use rstest::rstest;
use secrecy::SecretString;

use crate::passthrough::websocket::WebSocketState;
use crate::passthrough_openai_routes::testing::SocketEvent;
use crate::passthrough_openai_routes::tests::testing::user_key;
use crate::passthrough_vertex_live::error::VertexLiveError;
use crate::passthrough_vertex_live::registration::live_args;
use crate::passthrough_vertex_live::upstream::{live_target, upstream_headers};
use crate::passthrough_vertex_live::vertex_live_route;

use super::support::{BIDI, TOKEN, connected, harness, setup, socket};

fn header_pairs(project: &str, client: &[(&str, &str)]) -> Vec<(String, String)> {
    let caller = socket(client, WebSocketState::Connected);
    upstream_headers(&SecretString::from(TOKEN), project, &caller.headers)
        .into_iter()
        .collect()
}

fn pair(name: &str, value: &str) -> (String, String) {
    (name.to_owned(), value.to_owned())
}

#[rstest]
#[case::regional("us-central1", "us-central1-aiplatform.googleapis.com")]
#[case::global("global", "aiplatform.googleapis.com")]
#[case::multi_region("eu", "aiplatform.eu.rep.googleapis.com")]
#[case::empty_location_defaults("", "us-central1-aiplatform.googleapis.com")]
fn upstream_target_host(#[case] location: &str, #[case] host: &str) {
    assert_eq!(
        live_target(location).expect("the location is valid"),
        format!("wss://{host}{BIDI}")
    );
}

#[test]
fn upstream_target_refuses_an_invalid_location() {
    assert!(matches!(
        live_target("US-CENTRAL1"),
        Err(VertexLiveError::Location(_))
    ));
}

#[test]
fn upstream_headers_put_the_gateway_headers_first() {
    let headers = header_pairs(
        "token-project",
        &[
            ("authorization", "Bearer caller"),
            ("x-goog-api-client", "genai-js/1.0"),
            ("x-goog-user-project", "caller-project"),
            ("x-goog-request-params", "first"),
            ("x-goog-request-params", "second"),
            ("x-other", "dropped"),
        ],
    );
    assert_eq!(
        headers,
        vec![
            pair("Authorization", &format!("Bearer {TOKEN}")),
            pair("Content-Type", "application/json"),
            pair("x-goog-user-project", "token-project"),
            pair("x-goog-api-client", "genai-js/1.0"),
            pair("x-goog-request-params", "first"),
        ]
    );
}

#[test]
fn upstream_headers_keep_a_caller_project_when_the_token_has_none() {
    let headers = header_pairs("", &[("x-goog-user-project", "caller-project")]);
    assert_eq!(
        headers,
        vec![
            pair("Authorization", &format!("Bearer {TOKEN}")),
            pair("Content-Type", "application/json"),
            pair("x-goog-user-project", "caller-project"),
        ]
    );
}

#[tokio::test]
async fn upstream_invalid_host_location_is_a_route_error_after_accept() {
    let live = harness(setup(&[]));
    let client = connected();
    let key = user_key().expect("the test key builds");
    let outcome = vertex_live_route(
        &live.deps,
        &live_args("vertex_project=p&vertex_location=US-CENTRAL1"),
        &client,
        &key,
    )
    .await;
    assert!(matches!(outcome, Err(VertexLiveError::Location(_))));
    assert_eq!(client.events(), vec![SocketEvent::Accepted(None)]);
    assert!(live.failures.texts().is_empty());
    assert!(live.relay.calls().is_empty());
}
