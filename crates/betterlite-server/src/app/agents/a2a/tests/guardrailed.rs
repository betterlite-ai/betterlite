use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::str::from_utf8;
use std::sync::Arc;
use std::time::Duration;

use axum::body::to_bytes;
use axum::http::StatusCode;
use betterlite_auth::agent_registry::AgentRegistryApi as _;
use betterlite_config::loader::ConfigLoader;
use betterlite_core::agents::json::AgentJson;
use betterlite_guardrails::guardrail_startup::from_config::start_from_config;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as Captured;
use betterlite_http_fixture::server::serve;
use serde::Deserialize;
use tower::ServiceExt as _;

use super::setup::{V03, invoke};
use super::{MASTER_KEY, PARAMS, agent, json, routes, send_request, with_key_auth};
use crate::app::callbacks::start;
use crate::app::inference::evals::tests::{blocking_guardrail, capture, guardrail_settings};
use crate::app::tests::started_state;
use crate::state::ServerState;

const SCAN: &str = "POST /beta/litellm_basic_guardrail_api HTTP/1.1";
const CARD_LINE: &str = "GET /a2a/.well-known/agent-card.json HTTP/1.1";
const CORE_PARAMS: &str =
    r#"{"message":{"role":"ROLE_USER","parts":[{"text":"hi"}],"messageId":"m-1"}}"#;
// the native transport speaks core v1.0 to the agent whatever the card's version (docs/deviations/B4801.yaml)
const CORE_EVENTS: &str = concat!(
    r#"data: {"jsonrpc":"2.0","id":"agent-1","result":{"statusUpdate":{"taskId":"task-1","contextId":"ctx-1","status":{"state":"TASK_STATE_WORKING","message":{"messageId":"status-1","role":"ROLE_AGENT","parts":[{"text":"Call Ana "}]}}}}}"#,
    "\n\n",
    r#"data: {"jsonrpc":"2.0","id":"agent-1","result":{"artifactUpdate":{"taskId":"task-1","contextId":"ctx-1","artifact":{"artifactId":"artifact-1","parts":[{"text":"at 555-0100."},{"data":{"ticket":"7"}}]}}}}"#,
    "\n\n",
    r#"data: {"jsonrpc":"2.0","id":"agent-1","result":{"statusUpdate":{"taskId":"task-1","contextId":"ctx-1","status":{"state":"TASK_STATE_COMPLETED"}}}}"#,
    "\n\n"
);
// the v0.3 frames the caller gets for those events, under the caller's JSON-RPC id
const WORKING: &str = r#"{"jsonrpc":"2.0","id":"setup","result":{"kind":"status-update","taskId":"task-1","contextId":"ctx-1","status":{"state":"working","message":{"kind":"message","role":"agent","messageId":"status-1","parts":[{"kind":"text","text":"Call Ana "}]}},"final":false}}"#;
const ARTIFACT: &str = r#"{"jsonrpc":"2.0","id":"setup","result":{"kind":"artifact-update","taskId":"task-1","contextId":"ctx-1","artifact":{"artifactId":"artifact-1","parts":[{"kind":"text","text":"at 555-0100."},{"kind":"data","data":{"ticket":"7"}}]},"append":false,"lastChunk":false}}"#;
const COMPLETED: &str = r#"{"jsonrpc":"2.0","id":"setup","result":{"kind":"status-update","taskId":"task-1","contextId":"ctx-1","status":{"state":"completed"},"final":true}}"#;

// the id is a fresh uuid per call, so it is the one field the test does not pin
#[derive(Deserialize)]
struct StreamCall {
    jsonrpc: String,
    id: String,
    method: String,
    params: AgentJson,
}

// the scan request's texts; its structured_messages carry A2A messages the chat message type can't read
#[derive(Deserialize)]
struct Scanned {
    texts: Vec<String>,
}

// the guardrails start from the config and the callbacks start the way the server's startup runs them
async fn guarded_state(guardrails: &str) -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!(
        "general_settings:\n  master_key: {MASTER_KEY}\n{guardrails}"
    ))
    .unwrap();
    let state = Box::pin(started_state(&config)).await;
    let runtime = &state.shared.guardrails.runtime;
    start_from_config(runtime, &config.sections.guardrail_params)
        .await
        .unwrap();
    start(&state).await.unwrap();
    state
}

fn register(state: &ServerState, address: SocketAddr) {
    let registration = V03.replace("agent.test", &address.to_string());
    state
        .shared
        .agents
        .registry
        .register_agent(agent(&registration));
}

// LiteLLM answers this block with a 500 JSON-RPC -32603 (docs/deviations/B8992.yaml)
#[tokio::test]
async fn a_blocked_pre_call_scan_answers_400_before_the_agent_is_called() {
    let scanner = blocking_guardrail();
    let upstream = serve(reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let state = guarded_state(&guardrail_settings(scanner.address)).await;
    register(&state, upstream.address);
    let application = with_key_auth(routes(&state), &state);
    let response = application.oneshot(send_request()).await.unwrap();
    let scan = capture(scanner).await.unwrap();
    assert_eq!(scan.line, SCAN);
    let scanned: Scanned = serde_json::from_str(&scan.body).unwrap();
    assert_eq!(scanned.texts, ["hi"]);
    assert!(matches!(
        capture(upstream).await,
        Err(FixtureError::NoRequest)
    ));
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let answer = json(from_utf8(&bytes).unwrap());
    assert_eq!(answer, json(r#"{"detail":"eval policy denied"}"#));
}

// the agent is registered without credentials, so no header to it may carry the caller's key
fn assert_agent_calls(card: &Captured, streamed: &Captured) {
    assert_eq!(card.line, CARD_LINE);
    assert!(!card.head.contains(MASTER_KEY), "{}", card.head);
    assert_eq!(streamed.line, "POST / HTTP/1.1");
    let head = streamed.head.to_ascii_lowercase();
    assert!(head.contains("a2a-version: 1.0\r\n"), "{head}");
    assert!(head.contains("accept: text/event-stream\r\n"), "{head}");
    assert!(!head.contains("authorization:"), "{head}");
    assert!(!head.contains(MASTER_KEY), "{head}");
    let call: StreamCall = serde_json::from_str(&streamed.body).unwrap();
    assert_eq!(call.jsonrpc, "2.0");
    assert!(!call.id.is_empty());
    assert_eq!(call.method, "SendStreamingMessage");
    assert_eq!(call.params, json(CORE_PARAMS));
}

// LiteLLM never scans these events (docs/deviations/B8992.yaml); the block_only scan runs once the stream is exhausted and rewrites copies, so the client keeps what the agent sent until the stream owner delivers rewrites
#[tokio::test]
async fn a_url_agent_stream_is_scanned_once_as_one_joined_text() {
    let verdict = r#"{"action":"GUARDRAIL_INTERVENED","texts":["Call [NAME] at [PHONE]."]}"#;
    let json_type = [("content-type", "application/json")];
    let scanner = serve(reply("200 OK", &json_type, verdict), Duration::ZERO).unwrap();
    let stream_type = [("content-type", "text/event-stream")];
    let events = serve(reply("200 OK", &stream_type, CORE_EVENTS), Duration::ZERO).unwrap();
    let card = format!(
        r#"{{"name":"helper","url":"http://{}/","version":"1.0","capabilities":{{"streaming":true}},"defaultInputModes":["text"],"defaultOutputModes":["text"],"skills":[]}}"#,
        events.address
    );
    let cards = serve(reply("200 OK", &json_type, &card), Duration::ZERO).unwrap();
    let settings = guardrail_settings(scanner.address).replace("pre_call", "post_call");
    let state = guarded_state(&settings).await;
    register(&state, cards.address);
    let application = with_key_auth(routes(&state), &state);
    let response = application
        .oneshot(invoke("message/stream", PARAMS))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 16_384).await.unwrap();
    let body = from_utf8(&bytes).unwrap();
    assert!(!body.contains("[DONE]"), "{body}");
    let frames: Vec<AgentJson> = body
        .split_terminator("\n\n")
        .map(|frame| json(frame.strip_prefix("data: ").unwrap()))
        .collect();
    assert_eq!(frames, [json(WORKING), json(ARTIFACT), json(COMPLETED)]);
    assert_agent_calls(
        &capture(cards).await.unwrap(),
        &capture(events).await.unwrap(),
    );
    let scan = capture(scanner).await.unwrap();
    assert_eq!(scan.line, SCAN);
    let scanned: Scanned = serde_json::from_str(&scan.body).unwrap();
    assert_eq!(scanned.texts, ["Call Ana at 555-0100."]);
}
