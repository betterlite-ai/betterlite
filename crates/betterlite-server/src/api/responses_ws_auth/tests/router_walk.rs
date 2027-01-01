use futures_util::future::join;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_core::api::response_id_codecs::response::decode_response_id;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use futures_util::{FutureExt as _, SinkExt as _, StreamExt as _};
use http::Request;
use rstest::rstest;
use tokio::io::AsyncWriteExt as _;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{accept_async, accept_hdr_async};

use super::super::{PATH, Socket, SocketError, live::gateway};
use super::FLAT;
use super::network::{Client, connect, receive, refused, server};
use super::wiring::Records;
use crate::api::realtime_websocket_route::attempt::tests::completed;
use crate::api::realtime_websocket_route::tests::CaptureRequest;
use crate::app::inference::pre_call::pre_call_step;
use crate::app::inference::router_completion::tests::install_router;
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::routes::tests::{router, state_in};
use crate::state::ServerState;

const LIMIT: Duration = Duration::from_secs(10);
const FIRST: &str =
    r#"{"type":"response.create","model":"gpt-4o","service_tier":"auto","input":"hello"}"#;
const FAIL: &str =
    r#"{"type":"error","error":{"type":"invalid_request_error","message":"bad input"}}"#;

struct Session {
    state: Arc<ServerState>,
    client: Client,
    upstream: TcpListener,
    stream: TcpStream,
}

async fn open(tasks: &mut JoinSet<()>, params: &str, retries: u32) -> Session {
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = upstream.local_addr().unwrap();
    let primary = params.replace("PROVIDER", &address.to_string());
    let source = format!(
        "general_settings: {{master_key: sk-fixed}}
router_settings: {{num_retries: {retries}, fallbacks: [{{primary: [backup]}}]}}
model_list:
  - model_name: primary
    litellm_params: {{{primary}}}
  - model_name: backup
    model_info: {{id: backup-id}}
    litellm_params:
      model: openai/gpt-4o
      api_base: http://{address}/v1
      api_key: sk-backup
      max_output_tokens: 123
      extra_body: {{service_tier: flex}}"
    );
    let lookup = BTreeMap::from([(
        "REALTIME_WEBSOCKET_MAX_MESSAGE_SIZE_BYTES".to_owned(),
        "1024".to_owned(),
    )]);
    let config = ConfigLoader {
        lookup: lookup.clone(),
    }
    .load(&source)
    .unwrap();
    let state = state_in(&config, lookup);
    assert!(install_router(&state, false));
    let app = router(Arc::clone(&state), Router::new(), Router::new());
    let mut client = connect("/v1/responses?model=primary", app, tasks, "beta").await;
    client.send(Message::text(FIRST)).await.unwrap();
    let (stream, _) = timeout(LIMIT, upstream.accept()).await.unwrap().unwrap();
    Session {
        state,
        client,
        upstream,
        stream,
    }
}

#[tokio::test]
async fn walk_fallback_after_raise() {
    let mut tasks = JoinSet::new();
    let params = "model: azure/gpt-4o, api_key: sk-first";
    let Session {
        mut client, stream, ..
    } = open(&mut tasks, params, 0).await;
    let mut captured = None;
    let mut backend = accept_hdr_async(stream, CaptureRequest(&mut captured))
        .await
        .unwrap();
    let request = captured.unwrap();
    assert_eq!(
        request.headers().get("authorization").unwrap(),
        "Bearer sk-backup"
    );
    assert_eq!(
        request.headers().get("content-type").unwrap(),
        "application/json"
    );
    let frame: JsonObject =
        serde_json::from_str(receive(&mut backend).await.to_text().unwrap()).unwrap();
    let expected: JsonObject = serde_json::from_str(r#"{"type":"response.create","model":"gpt-4o","input":"hello","service_tier":"flex","max_output_tokens":123}"#).unwrap();
    assert_eq!(frame, expected);
    let reply = Message::text(r#"{"type":"response.created","response":{"id":"resp_1"}}"#);
    backend.send(reply).await.unwrap();
    let event: JsonObject =
        serde_json::from_str(receive(&mut client).await.to_text().unwrap()).unwrap();
    let Some(Json::Object(response)) = event.get("response") else {
        panic!("missing response")
    };
    let Some(Json::Text(id)) = response.get("id") else {
        panic!("missing response id")
    };
    let decoded = decode_response_id(id);
    assert_eq!(decoded.model_id, Some(Some("backup-id".to_owned())));
    assert_eq!(decoded.response_id.as_deref(), Some("resp_1"));
    client.close(None).await.unwrap();
    tasks.shutdown().await;
}

#[rstest]
#[case::router_retries(2, 0, 1)]
#[case::deployment_retries(0, 1, 2)]
#[tokio::test]
async fn walk_deployment_retries(
    #[case] router_count: u32,
    #[case] deployment: u32,
    #[case] expected: u64,
) {
    let mut tasks = JoinSet::new();
    let params = format!("model: azure/gpt-4o, api_key: sk-first, num_retries: {deployment}");
    let Session {
        state,
        stream,
        mut client,
        ..
    } = open(&mut tasks, &params, router_count).await;
    let mut backend = accept_async(stream).await.unwrap();
    let _frame = receive(&mut backend).await;
    let calls = state.shared.router_calls.get().unwrap();
    {
        let counts = calls.completion.counters.lock().unwrap();
        assert_eq!(counts.get("azure/gpt-4o").unwrap().total, expected);
        assert_eq!(counts.get("primary").unwrap().fail, expected);
        assert_eq!(counts.get("openai/gpt-4o").unwrap().total, 1);
    }
    client.close(None).await.unwrap();
    tasks.shutdown().await;
}

const OPENAI: &str = "model: openai/gpt-4o, api_key: sk-first, api_base: http://PROVIDER/v1";

#[tokio::test]
async fn walk_refusal_not_retried() {
    let mut tasks = JoinSet::new();
    let Session {
        state,
        client,
        upstream,
        mut stream,
    } = open(&mut tasks, OPENAI, 2).await;
    stream
        .write_all(b"HTTP/1.1 429 Error\r\nContent-Length: 0\r\n\r\n")
        .await
        .unwrap();
    refused(client).await;
    completed(&state, "openai/gpt-4o", 1).await;
    assert!(upstream.accept().now_or_never().is_none());
    tasks.shutdown().await;
}

#[tokio::test]
async fn walk_dial_failure() {
    let mut tasks = JoinSet::new();
    let Session {
        state,
        mut client,
        upstream,
        stream,
    } = open(&mut tasks, OPENAI, 2).await;
    drop(stream);
    let Message::Close(Some(close)) = receive(&mut client).await else {
        panic!("expected close without an error frame")
    };
    assert_eq!(u16::from(close.code), 1011);
    assert!(close.reason.as_str().starts_with("Internal server error: "));
    completed(&state, "openai/gpt-4o", 1).await;
    assert!(upstream.accept().now_or_never().is_none());
    tasks.shutdown().await;
}

#[rstest]
#[case::key("api_key: sk-azure", "Bearer sk-azure", Some("sk-azure"))]
#[case::token("azure_ad_token: test-token", "Bearer test-token", None)]
#[tokio::test]
async fn walk_azure_handshake(#[case] auth: &str, #[case] bearer: &str, #[case] key: Option<&str>) {
    let mut tasks = JoinSet::new();
    let params = format!("model: azure/gpt-4o, api_base: http://PROVIDER, {auth}");
    let Session {
        stream, mut client, ..
    } = open(&mut tasks, &params, 0).await;
    let mut captured = None;
    let mut backend = accept_hdr_async(stream, CaptureRequest(&mut captured))
        .await
        .unwrap();
    let request = captured.unwrap();
    assert_eq!(request.uri().path(), "/openai/v1/responses");
    assert_eq!(request.headers().get("authorization").unwrap(), bearer);
    assert_eq!(
        request
            .headers()
            .get("api-key")
            .map(|value| value.to_str().unwrap()),
        key
    );
    let _first = receive(&mut backend).await;
    client.close(None).await.unwrap();
    tasks.shutdown().await;
}

#[tokio::test]
async fn walk_backend_message_limit() {
    let mut tasks = JoinSet::new();
    let Session {
        stream, mut client, ..
    } = open(&mut tasks, OPENAI, 0).await;
    let mut backend = accept_async(stream).await.unwrap();
    let _first = receive(&mut backend).await;
    let exact = Message::text("a".repeat(1024));
    backend.send(exact.clone()).await.unwrap();
    assert_eq!(receive(&mut client).await, exact);
    backend.send(Message::text("b".repeat(1025))).await.unwrap();
    assert!(
        timeout(Duration::from_secs(1), client.next())
            .await
            .is_err()
    );
    client.close(None).await.unwrap();
    tasks.shutdown().await;
}

#[derive(Default)]
struct OneTurn {
    first: AtomicBool,
    received: Notify,
    frames: Mutex<Vec<String>>,
}

#[async_trait]
impl Socket for OneTurn {
    async fn receive(&self) -> Result<String, SocketError> {
        if !self.first.swap(true, Ordering::Relaxed) {
            return Ok(FLAT.to_owned());
        }
        self.received.notified().await;
        Err(SocketError::Disconnected)
    }
    async fn send(&self, text: &str) -> Result<(), SocketError> {
        self.frames.lock().unwrap().push(text.to_owned());
        self.received.notify_one();
        Ok(())
    }
    async fn close(&self, code: u16, reason: &str) {
        panic!("unexpected close {code} {reason}")
    }
}

#[tokio::test]
async fn walk_returned_failure() {
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let state = server(&format!("http://{}", upstream.local_addr().unwrap()));
    let record = Records::default();
    install_hooks_service(&state.shared.proxy_logging, Arc::new(record.clone()));
    let live = gateway(&state, pre_call_step(&state), Router::new());
    let socket = Arc::new(OneTurn::default());
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let request = Request::get(PATH).body(()).unwrap();
    let session = live.session(
        Arc::<OneTurn>::clone(&socket),
        request.into_parts().0,
        key,
        Some("gpt-4o".to_owned()),
    );
    let provider = async {
        let (stream, _) = upstream.accept().await.unwrap();
        let mut backend = accept_async(stream).await.unwrap();
        let _first = receive(&mut backend).await;
        backend.send(Message::text(FAIL)).await.unwrap();
        let _closed = backend.next().await;
    };
    timeout(LIMIT, join(Box::pin(session), provider))
        .await
        .unwrap();
    assert_eq!(*socket.frames.lock().unwrap(), [FAIL]);
    let logs = record.0.lock().unwrap();
    let [mapped] = logs.as_slice() else {
        panic!("expected one failure hook, got {logs:?}")
    };
    assert!(
        mapped.contains("hook: ") && mapped.contains("400") && mapped.contains("bad input"),
        "{mapped}"
    );
}
