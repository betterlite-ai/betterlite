use std::collections::BTreeMap;
use std::time::Duration;

use crate::api::realtime_websocket_route::tests::CaptureRequest;
use axum::Router;
use betterlite_config::loader::ConfigLoader;
use futures_util::{FutureExt as _, SinkExt as _};
use tokio::io::AsyncWriteExt as _;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_tungstenite::accept_hdr_async;
use tokio_tungstenite::tungstenite::Message;

use super::FLAT;
use super::network::{Client, connect, receive, refused};
use crate::app::inference::router_completion::tests::install_router;
use crate::routes::tests::{router, state_for};

async fn open(tasks: &mut JoinSet<()>, retries: u32) -> (Client, TcpListener, TcpStream) {
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = upstream.local_addr().unwrap();
    let primary = if retries == 0 {
        "azure/gpt-4o".to_owned()
    } else {
        format!("openai/gpt-4o, api_base: http://{address}/v1")
    };
    let source = format!(
        "general_settings: {{master_key: sk-fixed}}
router_settings: {{num_retries: {retries}, fallbacks: [{{primary: [backup]}}]}}
model_list:
  - model_name: primary
    litellm_params: {{model: {primary}, api_key: sk-first}}
  - model_name: backup
    litellm_params: {{model: openai/gpt-4o, api_base: http://{address}/v1, api_key: sk-backup}}"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&source)
    .unwrap();
    let state = state_for(&config);
    assert!(install_router(&state, false));
    let app = router(state, Router::new(), Router::new());
    let mut client = connect("/v1/responses?model=primary", app, tasks, "beta").await;
    client.send(Message::text(FLAT)).await.unwrap();
    let (stream, _) = timeout(Duration::from_secs(10), upstream.accept())
        .await
        .unwrap()
        .unwrap();
    (client, upstream, stream)
}

#[tokio::test]
async fn walk_fallback_after_raise() {
    let mut tasks = JoinSet::new();
    let (mut client, _listener, stream) = open(&mut tasks, 0).await;
    let mut captured = None;
    let mut backend = accept_hdr_async(stream, CaptureRequest(&mut captured))
        .await
        .unwrap();
    let request = captured.unwrap();
    assert_eq!(
        request.headers().get("authorization").unwrap(),
        "Bearer sk-backup"
    );
    assert_eq!(receive(&mut backend).await, Message::text(FLAT));
    let reply = Message::text(r#"{"type":"response.created"}"#);
    backend.send(reply.clone()).await.unwrap();
    assert_eq!(receive(&mut client).await, reply);
    client.close(None).await.unwrap();
    tasks.shutdown().await;
}

#[tokio::test]
async fn walk_refusal_not_retried() {
    let mut tasks = JoinSet::new();
    let (client, upstream, mut stream) = open(&mut tasks, 2).await;
    stream
        .write_all(b"HTTP/1.1 429 Error\r\nContent-Length: 0\r\n\r\n")
        .await
        .unwrap();
    refused(client).await;
    assert!(upstream.accept().now_or_never().is_none());
    tasks.shutdown().await;
}

#[tokio::test]
async fn walk_dial_failure() {
    let mut tasks = JoinSet::new();
    let (mut client, upstream, stream) = open(&mut tasks, 2).await;
    drop(stream);
    let Message::Close(Some(close)) = receive(&mut client).await else {
        panic!("expected close without an error frame")
    };
    assert_eq!(u16::from(close.code), 1011);
    assert!(close.reason.as_str().starts_with("Internal server error: "));
    assert!(upstream.accept().now_or_never().is_none());
    tasks.shutdown().await;
}
