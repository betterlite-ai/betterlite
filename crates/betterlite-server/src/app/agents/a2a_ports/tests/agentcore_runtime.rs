use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_a2a::agentcore_transform::runtime::{
    AgentCoreRuntime as _, HttpRequest, SigningRequest,
};
use betterlite_core::agents::json::AgentJson;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::decisions::Json;
use betterlite_test_ports::refused_port::RefusedPort;
use futures_util::StreamExt as _;
use http::{Method, StatusCode};
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::SecretString;
use uuid::Uuid;

use super::super::error::A2aPortError;
use super::{QUICK, SLOW, agentcore, exchange, only, respond, texts};

pub(super) const RUNTIME_MODEL: &str =
    "agentcore/arn:aws:bedrock-agentcore:us-east-1:123456789012:runtime/oracle-agent";
pub(super) const RUNTIME_PATH: &str = "/runtimes/arn%3Aaws%3Abedrock-agentcore%3Aus-east-1%3A123456789012%3Aruntime%2Foracle-agent/invocations";
pub(super) const RPC_ANSWER: &str = r#"{"jsonrpc":"2.0","id":"req-1","result":{"kind":"message","role":"agent","parts":[{"kind":"text","text":"hi"}]}}"#;
const RPC_BODY: &[u8] = br#"{"jsonrpc":"2.0","method":"message/send"}"#;
const SESSION_HEADER: &str = "X-Amzn-Bedrock-AgentCore-Runtime-Session-Id";
const SESSION_ID: &str = "oracle-session-0123456789abcdef0123456789";

fn signed_headers() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("Authorization".to_owned(), "Bearer agent-jwt".to_owned()),
        ("Content-Type".to_owned(), "application/json".to_owned()),
        (SESSION_HEADER.to_owned(), SESSION_ID.to_owned()),
    ])
}

#[tokio::test]
async fn complete_url_puts_the_encoded_arn_under_the_runtime_endpoint() {
    let params = texts(&[("aws_bedrock_runtime_endpoint", "http://agentcore.test")]);
    let url = agentcore(SLOW)
        .complete_url(RUNTIME_MODEL, &params)
        .unwrap();
    assert_eq!(url, format!("http://agentcore.test{RUNTIME_PATH}"));
}

#[tokio::test]
async fn complete_url_refuses_a_model_without_the_agentcore_prefix() {
    let error = agentcore(SLOW)
        .complete_url("oracle-agent", &BTreeMap::new())
        .unwrap_err();
    assert!(matches!(error, A2aPortError::AgentCore(_)));
}

#[rstest]
#[case::configured(Some(SESSION_ID), SESSION_ID)]
#[case::generated(None, "litellm-session-00000000-0000-0000-0000-000000000007")]
#[tokio::test]
async fn session_id_prefers_the_configured_runtime_session(
    #[case] configured: Option<&str>,
    #[case] expected: &str,
) {
    let params = configured.map_or_else(BTreeMap::new, |session| {
        texts(&[("runtimeSessionId", session)])
    });
    let session = agentcore(SLOW)
        .session_id(&params, Uuid::from_u128(7))
        .unwrap();
    assert_eq!(session, expected);
}

#[tokio::test]
async fn user_id_reads_the_runtime_user_and_refuses_another_type() {
    let runtime = agentcore(SLOW);
    let named = texts(&[("runtimeUserId", "user-1")]);
    assert_eq!(runtime.user_id(&named).unwrap().as_deref(), Some("user-1"));
    let numbered = BTreeMap::from([("runtimeUserId".to_owned(), AgentJson::from(7_u8))]);
    assert!(matches!(
        runtime.user_id(&numbered),
        Err(A2aPortError::AgentCore(_))
    ));
}

#[rstest]
#[case::agent_key(Some("agent-jwt"), None, "Bearer agent-jwt")]
#[case::configured_bearer(None, Some("env-token"), "Bearer env-token")]
#[tokio::test]
async fn sign_sends_the_bearer_it_is_given(
    #[case] api_key: Option<&str>,
    #[case] configured: Option<&str>,
    #[case] expected: &str,
) {
    let mut runtime = agentcore(SLOW);
    runtime.configured_bearer = configured.map(SecretString::from);
    let headers = BTreeMap::from([(SESSION_HEADER.to_owned(), SESSION_ID.to_owned())]);
    let data = IndexMap::from([("jsonrpc".to_owned(), Json::Text("2.0".to_owned()))]);
    let key = api_key.map(SecretString::from);
    let url = format!("http://agentcore.test{RUNTIME_PATH}");
    let request = SigningRequest {
        headers: &headers,
        optional_params: &BTreeMap::new(),
        request_data: &data,
        api_base: &url,
        model: RUNTIME_MODEL,
        api_key: key.as_ref(),
    };
    let signed = runtime.sign(&request).await.unwrap();
    assert_eq!(signed.url, url);
    assert_eq!(signed.headers["Authorization"], expected);
    assert_eq!(
        signed.headers["Accept"],
        "application/json, text/event-stream"
    );
    assert_eq!(signed.headers[SESSION_HEADER], SESSION_ID);
    assert_eq!(
        serde_json::from_slice::<AgentJson>(&signed.body).unwrap(),
        serde_json::from_str::<AgentJson>(r#"{"jsonrpc":"2.0"}"#).unwrap()
    );
}

#[tokio::test]
async fn post_sends_the_signed_request_and_returns_the_answer() {
    let scripted = respond(StatusCode::OK, "application/json", RPC_ANSWER);
    let (result, seen) = exchange([scripted], Duration::ZERO, async |base: String| {
        let url = format!("{base}{RUNTIME_PATH}");
        let headers = signed_headers();
        let request = HttpRequest {
            url: &url,
            headers: &headers,
            body: RPC_BODY,
        };
        agentcore(SLOW).post(&request).await
    })
    .await;
    let response = result.unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(response.body, RPC_ANSWER.as_bytes());
    let sent = only(seen);
    assert_eq!(sent.method, Method::POST);
    assert_eq!(sent.uri, RUNTIME_PATH);
    assert_eq!(sent.headers["authorization"], "Bearer agent-jwt");
    assert_eq!(sent.headers["content-type"], "application/json");
    assert_eq!(
        sent.headers["x-amzn-bedrock-agentcore-runtime-session-id"],
        SESSION_ID
    );
    assert_eq!(sent.body, RPC_BODY);
}

#[tokio::test]
async fn post_keeps_a_refused_status_for_the_handler() {
    let scripted = respond(StatusCode::FORBIDDEN, "application/json", RPC_ANSWER);
    let (result, _seen) = exchange([scripted], Duration::ZERO, async |base: String| {
        let url = format!("{base}{RUNTIME_PATH}");
        let headers = signed_headers();
        let request = HttpRequest {
            url: &url,
            headers: &headers,
            body: RPC_BODY,
        };
        agentcore(SLOW).post(&request).await
    })
    .await;
    assert_eq!(result.unwrap().status, 403);
}

#[tokio::test]
async fn post_past_its_timeout_is_a_transport_deadline() {
    let scripted = respond(StatusCode::OK, "application/json", RPC_ANSWER);
    let (result, _seen) = exchange([scripted], SLOW, async |base: String| {
        let url = format!("{base}{RUNTIME_PATH}");
        let headers = signed_headers();
        let request = HttpRequest {
            url: &url,
            headers: &headers,
            body: RPC_BODY,
        };
        agentcore(QUICK).post(&request).await
    })
    .await;
    assert!(matches!(
        result,
        Err(A2aPortError::Transport(TransportError::Deadline(_)))
    ));
}

#[tokio::test]
async fn post_to_a_refused_port_is_a_connect_failure() {
    let closed = RefusedPort::bind().unwrap();
    let url = format!("http://{}{RUNTIME_PATH}", closed.address);
    let headers = signed_headers();
    let request = HttpRequest {
        url: &url,
        headers: &headers,
        body: RPC_BODY,
    };
    let result = agentcore(SLOW).post(&request).await;
    assert!(matches!(
        result,
        Err(A2aPortError::Transport(TransportError::Connect(_)))
    ));
}

#[tokio::test]
async fn post_stream_returns_the_status_content_type_and_lines() {
    let events = "data: {\"kind\":\"task\"}\n\ndata: {\"kind\":\"status-update\"}\n\n";
    let scripted = respond(StatusCode::OK, "text/event-stream", events);
    let (result, _seen) = exchange([scripted], Duration::ZERO, async |base: String| {
        let url = format!("{base}{RUNTIME_PATH}");
        let headers = signed_headers();
        let request = HttpRequest {
            url: &url,
            headers: &headers,
            body: RPC_BODY,
        };
        let streamed = agentcore(SLOW).post_stream(&request).await.unwrap();
        let lines: Vec<Result<String, A2aPortError>> = streamed.lines.collect().await;
        (streamed.status, streamed.content_type, lines)
    })
    .await;
    let (status, content_type, lines) = result;
    assert_eq!(status, 200);
    assert_eq!(content_type, "text/event-stream");
    let received: Vec<String> = lines
        .into_iter()
        .map(Result::unwrap)
        .filter(|line| !line.is_empty())
        .collect();
    assert_eq!(
        received,
        [
            "data: {\"kind\":\"task\"}",
            "data: {\"kind\":\"status-update\"}"
        ]
    );
}

#[tokio::test]
async fn post_stream_line_past_the_bound_is_a_line_failure() {
    let scripted = respond(
        StatusCode::OK,
        "text/event-stream",
        "data: ok\ndata: bad\ndata: past-the-bound\n\n",
    );
    let (lines, _seen) = exchange([scripted], Duration::ZERO, async |base: String| {
        let url = format!("{base}{RUNTIME_PATH}");
        let headers = signed_headers();
        let request = HttpRequest {
            url: &url,
            headers: &headers,
            body: RPC_BODY,
        };
        let mut runtime = agentcore(SLOW);
        runtime.client.limits.body_bytes = 8;
        let streamed = runtime.post_stream(&request).await.unwrap();
        streamed.lines.collect::<Vec<_>>().await
    })
    .await;
    assert_eq!(lines[0].as_ref().unwrap(), "data: ok");
    assert_eq!(lines.len(), 2);
    assert!(
        lines
            .iter()
            .any(|line| matches!(line, Err(A2aPortError::Lines(_))))
    );
}
