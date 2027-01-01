#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::http::Method;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_core::agents::json::AgentJson;
use betterlite_core::agents::{AgentKillSwitchConfig, AgentKillSwitchMethod};
use betterlite_http::error::HttpError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::RequestBody;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_server_management::kill_switch_management::client::{
    KillSwitchHttpClient as _, KillSwitchResponse as _, KillSwitchSendOptions,
};
use betterlite_server_management::kill_switch_management::delivery::fire_kill_switch;
use betterlite_server_management::kill_switch_management::request::KillSwitchRequest;
use encoding_rs::UTF_8;
use futures_util::StreamExt as _;
use futures_util::stream::iter;
use rstest::rstest;
use secrecy::SecretString;

use super::{KillSwitchClientError, KillSwitchReply, ServerKillSwitchClient};

const TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CHUNKS: usize = 8;
const NO_REDIRECTS: KillSwitchSendOptions = KillSwitchSendOptions {
    stream: true,
    follow_redirects: false,
};

fn client() -> ServerKillSwitchClient {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    ServerKillSwitchClient {
        http: ProxiedClient::outbound(&Arc::new(policy)).unwrap(),
    }
}

fn request(
    method: AgentKillSwitchMethod,
    headers: &[(&str, &str)],
    body: Option<BTreeMap<String, AgentJson>>,
) -> KillSwitchRequest {
    KillSwitchRequest {
        method,
        url: String::from("https://agent.example/stop?reason=admin"),
        reported_url: String::from("https://agent.example/stop"),
        headers: headers
            .iter()
            .map(|(name, value)| ((*name).to_owned(), SecretString::from(*value)))
            .collect(),
        body,
    }
}

fn reply_over(chunks: Vec<Result<Vec<u8>, HttpError>>) -> KillSwitchReply {
    KillSwitchReply {
        status: 200,
        body: iter(chunks).boxed().fuse(),
        decoder: UTF_8.new_decoder_without_bom_handling(),
        finished: false,
    }
}

// every body here decodes in a few chunks, so a reply that never ends fails instead of growing without bound
async fn texts(reply: &mut KillSwitchReply) -> Vec<String> {
    let mut collected = Vec::new();
    while let Some(chunk) = reply.next_text_chunk().await {
        collected.push(chunk.unwrap());
        assert!(collected.len() <= MAX_CHUNKS, "the reply never ended");
    }
    collected
}

#[rstest]
#[case::post(AgentKillSwitchMethod::Post, Method::POST)]
#[case::put(AgentKillSwitchMethod::Put, Method::PUT)]
#[case::patch(AgentKillSwitchMethod::Patch, Method::PATCH)]
#[case::delete(AgentKillSwitchMethod::Delete, Method::DELETE)]
#[case::get(AgentKillSwitchMethod::Get, Method::GET)]
#[tokio::test]
async fn the_request_keeps_the_configured_method(
    #[case] configured: AgentKillSwitchMethod,
    #[case] expected: Method,
) {
    let built = client()
        .build_request(&request(configured, &[], None), TIMEOUT)
        .unwrap();
    assert_eq!(built.method, expected);
}

#[tokio::test]
async fn the_request_carries_url_headers_body_and_timeout() {
    let body = BTreeMap::from([(String::from("reason"), AgentJson::from("admin"))]);
    let configured = request(
        AgentKillSwitchMethod::Post,
        &[("Authorization", "Bearer sk-live"), ("x-trace", "on")],
        Some(body),
    );
    let built = client().build_request(&configured, TIMEOUT).unwrap();
    assert_eq!(
        built.url.as_str(),
        "https://agent.example/stop?reason=admin"
    );
    assert!(built.query.is_empty());
    assert_eq!(built.deadline, TIMEOUT);
    let authorization = built.headers.get("authorization").unwrap();
    assert_eq!(authorization, "Bearer sk-live");
    assert!(authorization.is_sensitive());
    assert_eq!(built.headers.get("x-trace").unwrap(), "on");
    let RequestBody::Json(bytes) = built.body else {
        panic!("a configured body is sent as JSON");
    };
    let sent: AgentJson = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(sent["reason"], "admin");
}

#[tokio::test]
async fn a_switch_without_a_body_sends_none() {
    let built = client()
        .build_request(&request(AgentKillSwitchMethod::Post, &[], None), TIMEOUT)
        .unwrap();
    assert!(matches!(built.body, RequestBody::Empty));
    assert!(built.headers.is_empty());
}

#[tokio::test]
async fn a_header_name_that_http_refuses_fails_the_build() {
    let configured = request(AgentKillSwitchMethod::Post, &[("bad header", "on")], None);
    let error = client().build_request(&configured, TIMEOUT).unwrap_err();
    let KillSwitchClientError::HeaderName { name, .. } = error else {
        panic!("the header name is refused, got {error:?}");
    };
    assert_eq!(name, "bad header");
}

#[tokio::test]
async fn a_header_value_with_a_line_break_fails_the_build() {
    let configured = request(AgentKillSwitchMethod::Post, &[("x-trace", "a\nb")], None);
    let error = client().build_request(&configured, TIMEOUT).unwrap_err();
    assert!(matches!(error, KillSwitchClientError::HeaderValue { .. }));
}

#[tokio::test]
async fn an_unparsable_url_fails_the_build() {
    let mut configured = request(AgentKillSwitchMethod::Post, &[], None);
    configured.url = String::from("not a url");
    let error = client().build_request(&configured, TIMEOUT).unwrap_err();
    assert!(matches!(error, KillSwitchClientError::Url(_)));
}

#[tokio::test]
async fn a_character_split_across_reads_comes_out_whole() {
    let mut reply = reply_over(vec![Ok(vec![b'o', b'k', 0xC3]), Ok(vec![0xA9])]);
    assert_eq!(texts(&mut reply).await, ["ok", "\u{e9}"]);
}

#[tokio::test]
async fn a_read_holding_only_part_of_a_character_yields_nothing_yet() {
    let mut reply = reply_over(vec![Ok(vec![0xE2, 0x82]), Ok(Vec::new()), Ok(vec![0xAC])]);
    assert_eq!(texts(&mut reply).await, ["\u{20ac}"]);
}

#[tokio::test]
async fn a_body_ending_inside_a_character_ends_with_a_replacement() {
    let mut reply = reply_over(vec![Ok(vec![b'x', 0xE2, 0x82])]);
    assert_eq!(texts(&mut reply).await, ["x", "\u{fffd}"]);
    assert!(reply.next_text_chunk().await.is_none());
}

#[tokio::test]
async fn invalid_bytes_and_a_leading_mark_decode_like_python() {
    let mut reply = reply_over(vec![Ok(vec![0xEF, 0xBB, 0xBF, b'a', 0xFF, b'b'])]);
    assert_eq!(texts(&mut reply).await, ["\u{feff}a\u{fffd}b"]);
}

#[tokio::test]
async fn an_empty_body_yields_no_text() {
    let mut reply = reply_over(Vec::new());
    assert!(reply.next_text_chunk().await.is_none());
    assert!(reply.finished);
    assert_eq!(reply.status(), 200);
    reply.close().await.unwrap();
}

#[tokio::test]
async fn a_failed_read_is_reported() {
    let mut reply = reply_over(vec![Err(HttpError::Timeout)]);
    let error = reply.next_text_chunk().await.unwrap().unwrap_err();
    assert!(matches!(error, KillSwitchClientError::Read(_)));
}

#[tokio::test]
async fn the_webhook_answer_comes_back_through_fire_kill_switch() {
    let upstream = serve(
        reply("202 Accepted", &[("content-type", "text/plain")], "stopped"),
        Duration::ZERO,
    )
    .unwrap();
    let config: AgentKillSwitchConfig = serde_json::from_str(&format!(
        r#"{{"url":"http://{}/stop?reason=admin","method":"PUT","headers":{{"x-trace":"on"}},"auth":{{"type":"bearer","token":"sk-live"}}}}"#,
        upstream.address
    ))
    .unwrap();
    let result = fire_kill_switch("agent-1", &config, &client(), TIMEOUT).await;
    assert_eq!(result.status_code, Some(202));
    assert_eq!(result.response_body.as_deref(), Some("stopped"));
    assert_eq!(result.error, None);
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.line, "PUT /stop?reason=admin HTTP/1.1");
    let head = sent.head.to_lowercase();
    assert!(head.contains("authorization: bearer sk-live"));
    assert!(head.contains("x-trace: on"));
}

#[tokio::test]
async fn a_redirect_is_reported_without_following_it() {
    let upstream = serve(
        reply("302 Found", &[("location", "http://127.0.0.1:1/moved")], ""),
        Duration::ZERO,
    )
    .unwrap();
    let mut configured = request(AgentKillSwitchMethod::Post, &[], None);
    configured.url = format!("http://{}/stop", upstream.address);
    let kill_switch = client();
    let built = kill_switch.build_request(&configured, TIMEOUT).unwrap();
    let mut answered = kill_switch.send(built, NO_REDIRECTS).await.unwrap();
    assert_eq!(answered.status(), 302);
    assert!(texts(&mut answered).await.is_empty());
    upstream.finish().unwrap();
}

#[tokio::test]
async fn a_followed_redirect_reaches_the_new_location() {
    let upstream = serve(
        reply("302 Found", &[("location", "http://127.0.0.1:1/moved")], ""),
        Duration::ZERO,
    )
    .unwrap();
    let mut configured = request(AgentKillSwitchMethod::Get, &[], None);
    configured.url = format!("http://{}/stop", upstream.address);
    let kill_switch = client();
    let built = kill_switch.build_request(&configured, TIMEOUT).unwrap();
    let following = KillSwitchSendOptions {
        stream: true,
        follow_redirects: true,
    };
    let Err(error) = kill_switch.send(built, following).await else {
        panic!("the moved location refuses the connection");
    };
    assert!(matches!(error, KillSwitchClientError::Transport(_)));
    upstream.finish().unwrap();
}
