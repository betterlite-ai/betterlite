#![cfg(test)]

use std::collections::BTreeMap;
use std::iter::repeat_n;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::routing::post;
use betterlite_config::loader::ConfigLoader;
use betterlite_models::model_registration::JsonObject;
use bytes::Bytes;
use futures_util::{SinkExt as _, StreamExt as _, TryStreamExt as _, stream::iter};
use rstest::rstest;
use serde::Deserialize;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::sync::mpsc::{Receiver, channel};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message;

use super::{FIRST, LIMIT, connect, install_router, receive, router, state_in};
use crate::server::logging_start::fill_registry;
use crate::state::ServerState;

#[derive(Debug, Deserialize)]
struct Initiated {
    status: String,
    model: String,
    messages: Option<String>,
    litellm_call_id: String,
}

async fn supabase(
    tasks: &mut JoinSet<()>,
    replies: Arc<Semaphore>,
) -> (SocketAddr, Receiver<Initiated>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (sender, rows) = channel(8);
    let insert = post(move |body: Bytes| async move {
        let row: Initiated = serde_json::from_slice(&body).unwrap();
        sender.send(row).await.unwrap();
        replies.acquire().await.unwrap().forget();
        "[]"
    });
    let app = Router::new().route("/rest/v1/request_logs", insert);
    tasks.spawn(async move { axum::serve(listener, app).await.unwrap() });
    (address, rows)
}

fn configured(provider: SocketAddr, logs: SocketAddr, private: bool) -> Arc<ServerState> {
    let source = format!(
        "general_settings: {{master_key: sk-fixed}}
litellm_settings: {{callbacks: [supabase], turn_off_message_logging: {private}}}
model_list:
  - model_name: primary
    litellm_params: {{model: openai/gpt-4o, api_base: http://{provider}/v1, api_key: sk-provider}}"
    );
    let lookup = BTreeMap::from([
        ("SUPABASE_URL".to_owned(), format!("http://{logs}")),
        ("SUPABASE_KEY".to_owned(), "service-key".to_owned()),
    ]);
    let config = ConfigLoader {
        lookup: lookup.clone(),
    }
    .load(&source)
    .unwrap();
    let state = state_in(&config, lookup);
    assert!(install_router(&state, false));
    fill_registry(&config, &state).unwrap();
    state
}

#[rstest]
#[case::normal(false)]
#[case::redacted(true)]
#[tokio::test]
async fn walk_supabase_input(#[case] private: bool) {
    let mut tasks = JoinSet::new();
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (address, mut rows) = supabase(&mut tasks, Arc::new(Semaphore::new(2))).await;
    let state = configured(provider.local_addr().unwrap(), address, private);
    let app = router(state, Router::new(), Router::new());
    let mut client = connect("/v1/responses?model=primary", app, &mut tasks, "beta").await;
    client.send(Message::text(FIRST)).await.unwrap();
    let (stream, _) = timeout(LIMIT, provider.accept()).await.unwrap().unwrap();
    let connection = timeout(LIMIT, rows.recv()).await.unwrap().unwrap();
    assert_eq!(connection.status, "initiated");
    assert_eq!(connection.model, "gpt-4o");
    assert_eq!(connection.messages.as_deref(), private.then_some(""));
    assert!(!connection.litellm_call_id.is_empty());
    let mut backend = accept_async(stream).await.unwrap();
    let frame = receive(&mut backend).await;
    let input = timeout(LIMIT, rows.recv()).await.unwrap().unwrap();
    assert_eq!(input.status, "initiated");
    assert_eq!(input.model, "gpt-4o");
    if private {
        assert_eq!(input.messages.as_deref(), Some(""));
    } else {
        let expected: JsonObject = serde_json::from_str(frame.to_text().unwrap()).unwrap();
        let logged: JsonObject = serde_json::from_str(input.messages.as_deref().unwrap()).unwrap();
        assert_eq!(logged, expected);
    }
    assert_eq!(input.litellm_call_id, connection.litellm_call_id);
    client.close(None).await.unwrap();
    tasks.shutdown().await;
}

#[tokio::test]
async fn walk_slow_supabase() {
    let mut tasks = JoinSet::new();
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let replies = Arc::new(Semaphore::new(0));
    let (address, mut rows) = supabase(&mut tasks, Arc::clone(&replies)).await;
    let state = configured(provider.local_addr().unwrap(), address, false);
    let app = router(state, Router::new(), Router::new());
    let mut client = connect("/v1/responses?model=primary", app, &mut tasks, "beta").await;
    client.send(Message::text(FIRST)).await.unwrap();
    let (stream, _) = timeout(LIMIT, provider.accept()).await.unwrap().unwrap();
    let mut backend = accept_async(stream).await.unwrap();
    let first = receive(&mut backend).await;
    let frames = repeat_n(Message::text(FIRST), 4).map(Ok);
    client.send_all(&mut iter(frames)).await.unwrap();
    let forwarded = (&mut backend).take(4).try_collect::<Vec<_>>();
    assert_eq!(
        timeout(LIMIT, forwarded).await.unwrap().unwrap(),
        vec![first; 4]
    );
    let delivered = timeout(LIMIT, async {
        [
            rows.recv().await.unwrap(),
            rows.recv().await.unwrap(),
            rows.recv().await.unwrap(),
            rows.recv().await.unwrap(),
        ]
    })
    .await
    .unwrap();
    assert!(delivered.iter().all(|row| row.status == "initiated"));
    timeout(Duration::from_millis(250), rows.recv())
        .await
        .unwrap_err();
    replies.add_permits(4);
    client.close(None).await.unwrap();
    tasks.shutdown().await;
}
