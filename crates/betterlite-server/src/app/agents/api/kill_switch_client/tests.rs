#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_config::loader::ConfigLoader;
use betterlite_core::agents::json::AgentJson;
use betterlite_core::agents::{AgentKillSwitchAuth, AgentKillSwitchConfig, AgentKillSwitchMethod};
use betterlite_models::utf8_text::decode_replacing_invalid;
use betterlite_server_management::kill_switch_management::delivery::{
    DEFAULT_TIMEOUT, fire_kill_switch,
};
use betterlite_test_ports::refused_port::RefusedPort;
use rstest::rstest;
use secrecy::SecretString;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use super::{ProxiedKillSwitchClient, complete_text};
use crate::routes::tests::state_for;

const STOPPED: &[u8] =
    b"HTTP/1.1 202 Accepted\r\ncontent-type: text/plain\r\ncontent-length: 7\r\nconnection: close\r\n\r\nstopped";
// the body arrives as two chunks that cut the two bytes of "\u{e9}" apart
const SPLIT_CHARACTER: &[u8] = b"HTTP/1.1 200 OK\r\ncontent-type: text/plain; charset=utf-8\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n3\r\nab\xc3\r\n3\r\n\xa9cd\r\n0\r\n\r\n";

fn client() -> ProxiedKillSwitchClient {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("")
    .unwrap();
    ProxiedKillSwitchClient {
        http: state_for(&config).shared.http.clone(),
    }
}

fn switch(url: String) -> AgentKillSwitchConfig {
    AgentKillSwitchConfig {
        url,
        method: AgentKillSwitchMethod::Post,
        headers: BTreeMap::new(),
        query_params: BTreeMap::new(),
        body: None,
        auth: None,
    }
}

// one connection: the request text up to its declared body length, answered with the given bytes
async fn answer_once(listener: TcpListener, reply: &'static [u8]) -> String {
    let (mut socket, _) = listener.accept().await.unwrap();
    let mut received = Vec::new();
    let mut buffer = [0_u8; 4096];
    loop {
        let read = socket.read(&mut buffer).await.unwrap();
        assert_ne!(read, 0, "the client closed before its request ended");
        received.extend_from_slice(buffer.get(..read).unwrap());
        let text = decode_replacing_invalid(&received);
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            // header names may arrive title-cased, so the length is looked up case-insensitively
            let lowered = head.to_lowercase();
            let expected = lowered
                .lines()
                .find_map(|line| line.strip_prefix("content-length: "))
                .map_or(0, |length| length.parse::<usize>().unwrap());
            if body.len() >= expected {
                socket.write_all(reply).await.unwrap();
                socket.shutdown().await.unwrap();
                return text;
            }
        }
    }
}

async fn serving(reply: &'static [u8]) -> (String, JoinSet<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mut upstream = JoinSet::new();
    upstream.spawn(answer_once(listener, reply));
    (base, upstream)
}

#[tokio::test]
async fn the_webhook_gets_the_configured_method_query_headers_auth_and_body() {
    let (base, mut upstream) = serving(STOPPED).await;
    let mut config = switch(format!("{base}/stop?mode=hard"));
    config.method = AgentKillSwitchMethod::Put;
    config
        .headers
        .insert(String::from("x-trace"), String::from("on"));
    config
        .query_params
        .insert(String::from("agent"), String::from("a-1"));
    config.body = Some(BTreeMap::from([(
        String::from("reason"),
        AgentJson::String(String::from("drill")),
    )]));
    config.auth = Some(AgentKillSwitchAuth::Bearer {
        token: SecretString::from("sk-live"),
    });
    let result = fire_kill_switch("agent-1", &config, &client(), DEFAULT_TIMEOUT).await;
    let request = upstream.join_next().await.unwrap().unwrap();
    assert!(
        request.starts_with("PUT /stop?mode=hard&agent=a-1 HTTP/1.1\r\n"),
        "{request}"
    );
    let lowered = request.to_lowercase();
    assert!(lowered.contains("\r\nx-trace: on\r\n"), "{request}");
    assert!(
        lowered.contains("\r\nauthorization: bearer sk-live\r\n"),
        "{request}"
    );
    assert!(
        lowered.contains("\r\ncontent-type: application/json\r\n"),
        "{request}"
    );
    assert!(
        request.ends_with("\r\n\r\n{\"reason\":\"drill\"}"),
        "{request}"
    );
    assert_eq!(result.status_code, Some(202));
    assert_eq!(result.response_body.as_deref(), Some("stopped"));
    assert_eq!(result.error, None);
    assert_eq!(result.url, format!("{base}/stop"));
}

#[tokio::test]
async fn a_webhook_without_a_body_gets_no_content_type() {
    let (base, mut upstream) = serving(STOPPED).await;
    let result = fire_kill_switch(
        "agent-1",
        &switch(format!("{base}/stop")),
        &client(),
        DEFAULT_TIMEOUT,
    )
    .await;
    let request = upstream.join_next().await.unwrap().unwrap();
    assert!(request.starts_with("POST /stop HTTP/1.1\r\n"), "{request}");
    assert!(
        !request.to_lowercase().contains("content-type"),
        "{request}"
    );
    assert_eq!(result.status_code, Some(202));
}

#[tokio::test]
async fn a_character_split_across_two_chunks_reads_whole() {
    let (base, mut upstream) = serving(SPLIT_CHARACTER).await;
    let result = fire_kill_switch(
        "agent-1",
        &switch(format!("{base}/stop")),
        &client(),
        DEFAULT_TIMEOUT,
    )
    .await;
    upstream.join_next().await.unwrap().unwrap();
    assert_eq!(result.status_code, Some(200));
    assert_eq!(result.response_body.as_deref(), Some("ab\u{e9}cd"));
}

#[tokio::test]
async fn an_unreachable_webhook_reports_the_failure_without_a_status() {
    let closed = RefusedPort::bind().unwrap();
    let result = fire_kill_switch(
        "agent-1",
        &switch(format!("http://{}/stop", closed.address)),
        &client(),
        DEFAULT_TIMEOUT,
    )
    .await;
    assert_eq!(result.status_code, None);
    assert_eq!(result.response_body, None);
    assert_ne!(result.error, None);
}

#[tokio::test]
async fn a_header_name_a_request_cannot_carry_fails_before_any_connection() {
    let mut config = switch(String::from("http://127.0.0.1:1/stop"));
    config
        .headers
        .insert(String::from("bad header"), String::from("on"));
    let result = fire_kill_switch("agent-1", &config, &client(), DEFAULT_TIMEOUT).await;
    assert_eq!(result.status_code, None);
    assert_eq!(
        result.error.as_deref(),
        Some("the kill switch header name \"bad header\" is not a valid header name")
    );
}

// httpx's incremental decoder with errors="replace": an invalid byte reads as U+FFFD at once, only an unfinished last character waits
#[rstest]
#[case::unfinished_character(b"ab\xc3", "ab", b"\xc3")]
#[case::invalid_byte(b"a\xffb", "a\u{fffd}b", b"")]
#[case::invalid_last_byte(b"ab\xff", "ab\u{fffd}", b"")]
#[case::invalid_then_unfinished(b"a\xffb\xc3", "a\u{fffd}b", b"\xc3")]
fn the_buffer_keeps_only_an_unfinished_last_character(
    #[case] buffer: &[u8],
    #[case] text: &str,
    #[case] kept: &[u8],
) {
    let mut pending = buffer.to_vec();
    assert_eq!(complete_text(&mut pending), text);
    assert_eq!(pending, kept);
}

#[test]
fn a_character_held_after_an_invalid_byte_reads_whole_with_the_next_chunk() {
    let mut pending = b"a\xffb\xc3".to_vec();
    assert_eq!(complete_text(&mut pending), "a\u{fffd}b");
    pending.extend_from_slice(b"\xa9");
    assert_eq!(complete_text(&mut pending), "\u{e9}");
    assert!(pending.is_empty());
}
