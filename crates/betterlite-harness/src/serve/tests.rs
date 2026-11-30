#![cfg(test)]

pub(crate) mod support;

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use tokio::time::{Instant, sleep, timeout};

use self::support::{FakeSdk, TestClient};
use crate::serve::HARNESS_PROCESS_KILL_GRACE;

use super::gateway_sender;

#[tokio::test]
async fn lifecycle_a_server_listens_on_a_free_port_and_stops() {
    let endpoint = support::endpoint(Some(support::ENDPOINT_MODEL), false);
    let sdk = FakeSdk::complete(support::object(r#"{"ok":true}"#));
    let mut server = support::sdk_server(Arc::clone(&endpoint), sdk).await;
    assert_ne!(server.port, 0);
    assert_eq!(server.url, format!("http://127.0.0.1:{}", server.port));
    assert!(Arc::ptr_eq(&server.endpoint, &endpoint));
    let session = support::token(&endpoint);
    let mut client = TestClient::connect(server.port).await;
    let reply = support::call_with_token(&mut client, &session, "GET", "/models", b"").await;
    assert_eq!(reply.status, 200);
    assert!(support::connects(server.port).await);
    server.stop().await.unwrap();
    assert!(!support::connects(server.port).await);
    server.stop().await.unwrap();
}

#[test]
fn lifecycle_the_stop_grace_is_five_seconds() {
    assert_eq!(HARNESS_PROCESS_KILL_GRACE, Duration::from_secs(5));
}

#[test]
fn lifecycle_the_gateway_sender_is_built_only_for_a_gateway_endpoint() {
    let sdk_endpoint = support::endpoint(None, false);
    assert!(gateway_sender(&sdk_endpoint, None).unwrap().is_none());
    let gateway_endpoint = support::endpoint(Some(support::ENDPOINT_MODEL), true);
    assert!(gateway_sender(&gateway_endpoint, None).unwrap().is_some());
}

#[tokio::test]
async fn lifecycle_two_servers_get_different_ports() {
    let first = support::sdk_server(support::endpoint(None, false), FakeSdk::pending()).await;
    let second = support::sdk_server(support::endpoint(None, false), FakeSdk::pending()).await;
    assert_ne!(first.port, second.port);
    assert!(support::connects(first.port).await);
    assert!(support::connects(second.port).await);
}

#[tokio::test(start_paused = true)]
async fn lifecycle_a_streaming_request_is_dropped_after_the_grace() {
    let endpoint = support::endpoint(Some(support::ENDPOINT_MODEL), false);
    let sdk = FakeSdk::chunks_then_pending(vec![Bytes::from_static(b"first")]);
    let mut server = support::sdk_server(Arc::clone(&endpoint), sdk).await;
    let session = support::token(&endpoint);
    let mut client = TestClient::connect(server.port).await;
    let auth = support::bearer(&session);
    let request = support::request_bytes(
        "POST",
        "/v1/messages",
        &[("Authorization", auth.as_str())],
        br#"{"stream":true}"#,
    );
    client.send_raw(&request).await;
    let head = client.read_head().await;
    assert_eq!(head.status, 200);
    let started = Instant::now();
    server.stop().await.unwrap();
    assert!(started.elapsed() >= HARNESS_PROCESS_KILL_GRACE);
    let rest = client.read_rest().await;
    assert!(support::holds(&rest, b"first"));
    assert!(!rest.ends_with(b"0\r\n\r\n"));
    sleep(Duration::from_millis(1)).await;
    assert_eq!(endpoint.usage().calls, 1);
}

#[tokio::test]
async fn lifecycle_dropping_the_server_ends_an_open_stream() {
    let endpoint = support::endpoint(Some(support::ENDPOINT_MODEL), false);
    let sdk = FakeSdk::chunks_then_pending(vec![Bytes::from_static(b"first")]);
    let server = support::sdk_server(Arc::clone(&endpoint), sdk).await;
    let port = server.port;
    let session = support::token(&endpoint);
    let mut client = TestClient::connect(port).await;
    let auth = support::bearer(&session);
    let request = support::request_bytes(
        "POST",
        "/v1/messages",
        &[("Authorization", auth.as_str())],
        br#"{"stream":true}"#,
    );
    client.send_raw(&request).await;
    let head = client.read_head().await;
    assert_eq!(head.status, 200);
    let first = client.read_chunk().await;
    assert_eq!(first.as_slice(), b"first");
    drop(server);
    let rest = timeout(Duration::from_secs(1), client.read_rest())
        .await
        .expect("the dropped server ends its open stream");
    assert!(!rest.ends_with(b"0\r\n\r\n"));
    sleep(Duration::from_millis(1)).await;
    assert_eq!(endpoint.usage().calls, 1);
}

#[tokio::test(start_paused = true)]
async fn lifecycle_a_pending_request_is_answered_with_503_at_the_hard_stop() {
    let endpoint = support::endpoint(Some(support::ENDPOINT_MODEL), false);
    let sdk = FakeSdk::pending();
    let mut server = support::sdk_server(Arc::clone(&endpoint), Arc::clone(&sdk)).await;
    let session = support::token(&endpoint);
    let mut client = TestClient::connect(server.port).await;
    let auth = support::bearer(&session);
    let request = support::request_bytes(
        "POST",
        "/messages",
        &[("Authorization", auth.as_str())],
        b"{}",
    );
    client.send_raw(&request).await;
    sdk.wait_until_called().await;
    let started = Instant::now();
    server.stop().await.unwrap();
    assert!(started.elapsed() >= HARNESS_PROCESS_KILL_GRACE);
    let reply = client.read_reply().await;
    assert_eq!(reply.status, 503);
    assert!(reply.body.is_empty());
    assert_eq!(sdk.calls().len(), 1);
}
