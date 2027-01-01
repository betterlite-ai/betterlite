use std::collections::BTreeMap;
use std::net::SocketAddr;

use aws_smithy_eventstream::frame::write_message_to;
use aws_smithy_types::event_stream::{Header, HeaderValue, Message};
use aws_smithy_types::str_bytes::StrBytes;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::serve_each;
use betterlite_models::decisions::Json;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_sdk::router_completion::types::AsyncAnswer;
use rstest::rstest;

use super::provenance::named_request;
use super::upsert;
use crate::app::inference::router_completion::router_completion;
use crate::app::inference::router_completion::tests::{install_router, state_from};

const ANSWER: &str = r#"{"output":{"message":{"role":"assistant","content":[{"text":"converse-answer"}]}},"stopReason":"end_turn","usage":{"inputTokens":3,"outputTokens":2,"totalTokens":5}}"#;
const DROP_LIST: &str = "additional_drop_params";
const SESSION: &str = "aws_session_token";

fn startup_rows(address: SocketAddr) -> String {
    format!(
        "model_list:
  - model_name: startup
    model_info: {{id: startup-row}}
    litellm_params: {{model: bedrock/converse/test, api_base: 'http://{address}', aws_region_name: us-east-1, aws_access_key_id: startup-access, aws_secret_access_key: startup-secret, aws_session_token: startup-token}}
router_settings: {{num_retries: 0}}\n"
    )
}

// The live row drops its own session token, the way a database row's litellm_params can.
fn live_row(address: SocketAddr) -> DeploymentSpec {
    let params = format!(
        r#"{{"model":"bedrock/converse/test","api_base":"http://{address}","aws_region_name":"us-east-1","aws_access_key_id":"live-access","aws_secret_access_key":"live-secret","aws_session_token":"live-token","additional_drop_params":["aws_session_token"]}}"#
    );
    DeploymentSpec {
        model_name: "live".to_owned(),
        model_info: serde_json::from_str(r#"{"id":"live-row","db_model":true}"#).unwrap(),
        litellm_params: serde_json::from_str(&params).unwrap(),
        extra: RequestMap::new(),
    }
}

fn event(kind: &str, payload: &str) -> Vec<u8> {
    let text = |value: &str| HeaderValue::String(StrBytes::from(value.to_owned()));
    let headers = vec![
        Header::new(":event-type", text(kind)),
        Header::new(":message-type", text("event")),
        Header::new(":content-type", text("application/json")),
    ];
    let message = Message::new_from_parts(headers, payload.as_bytes().to_vec());
    let mut frames = Vec::new();
    write_message_to(&message, &mut frames).unwrap();
    frames
}

fn stream_answer() -> Vec<u8> {
    let delta = r#"{"contentBlockIndex":0,"delta":{"text":"converse-stream"}}"#;
    let mut frames = event("contentBlockDelta", delta);
    frames.extend(event("messageStop", r#"{"stopReason":"end_turn"}"#));
    let mut answer = format!(
        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\ncontent-type: application/vnd.amazon.eventstream\r\n\r\n",
        frames.len()
    )
    .into_bytes();
    answer.extend(frames);
    answer
}

async fn send(router: &RouterCompletion, mut request: RequestMap, stream: bool) {
    request.insert("stream".to_owned(), Json::Bool(stream));
    let answer = router.acompletion(request, None, None).await.unwrap();
    let AsyncAnswer::Stream(mut chunks) = answer else {
        assert!(!stream, "expected a streamed answer");
        return;
    };
    let mut read = Vec::new();
    while let Some(chunk) = chunks.next_chunk().await.unwrap() {
        read.push(chunk);
    }
    chunks.close().await;
    let text = serde_json::to_string(&read).unwrap();
    assert!(text.contains("converse-stream"), "{text}");
}

fn header<'head>(sent: &'head Request, name: &str) -> Option<&'head str> {
    sent.head.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name).then_some(value.trim())
    })
}

fn assert_signed(sent: &Request, access: &str, token: Option<&str>, path: &str) {
    assert_eq!(sent.line, format!("POST {path} HTTP/1.1"));
    let authorization = header(sent, "authorization").unwrap();
    let credential = format!("Credential={access}/");
    assert!(authorization.contains(&credential), "{authorization}");
    assert_eq!(header(sent, "x-amz-security-token"), token);
    let (_, signed) = authorization.split_once("SignedHeaders=").unwrap();
    assert_eq!(signed.contains("x-amz-security-token"), token.is_some());
}

// A live row's keys travel in the request, so the body and the unsigned headers must not carry any of them.
fn assert_keys_private(sent: &[Request], group: &str) {
    let keys = ["access", "secret", "token"].map(|part| format!("{group}-{part}"));
    for request in sent {
        let unsigned = request.head.lines().filter(|line| {
            let name = line.split_once(':').map_or("", |(key, _)| key);
            !name.eq_ignore_ascii_case("authorization")
                && !name.eq_ignore_ascii_case("x-amz-security-token")
        });
        for text in unsigned.chain([request.body.as_str()]) {
            for key in &keys {
                assert!(!text.contains(key.as_str()), "{key} leaked");
            }
        }
    }
}

// router.py merges the kwargs over the row, so the drop list comes from the request when it has one, even an empty one
#[rstest]
#[case::live_buffered(true, false)]
#[case::startup_buffered(false, false)]
#[case::startup_stream(false, true)]
#[tokio::test]
async fn drops_session_before_signing(#[case] live: bool, #[case] stream: bool) {
    let answer = if stream {
        stream_answer()
    } else {
        reply("200 OK", &[("content-type", "application/json")], ANSWER)
    };
    let upstream = serve_each(vec![answer; 2]).unwrap();
    let address = upstream.address;
    let state = state_from(&startup_rows(address), &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let (group, access, token) = if live {
        upsert(&state.shared.router, live_row(address));
        ("live", "live-access", "live-token")
    } else {
        ("startup", "startup-access", "startup-token")
    };
    let mut dropped = named_request(group);
    if !live {
        let list = Json::List(vec![Json::Text(SESSION.to_owned())]);
        dropped.insert(DROP_LIST.to_owned(), list);
    }
    send(&router, dropped, stream).await;
    let mut kept = named_request(group);
    kept.insert(DROP_LIST.to_owned(), Json::List(Vec::new()));
    send(&router, kept, stream).await;
    let sent = upstream.finish().unwrap();
    let [first, second] = sent.as_slice() else {
        panic!("each call sent one attempt");
    };
    let path = if stream {
        "/model/test/converse-stream"
    } else {
        "/model/test/converse"
    };
    assert_signed(first, access, None, path);
    assert_signed(second, access, Some(token), path);
    assert_keys_private(&sent, group);
}
