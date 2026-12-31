use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::to_bytes;
use axum::http::{Method, StatusCode};
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::messages_sse_events::stream::MessagesProviderStream as _;
use betterlite_http_fixture::server::serve_each;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use bytes::Bytes;
use rstest::rstest;
use tower::ServiceExt as _;

use super::{
    ANTHROPIC_MESSAGES, CALL_ID, GenericRequest, HEAD, Harness, LoggingHandle, MESSAGES_PATH,
    MODEL, TAIL, converted, fixture, from_events, gateway, last_request, messages_body, request,
    stream_reply,
};
use crate::app::inference::shared_stream_ports::ProxyMessagesStreams;
use crate::app::inference::stream_generator::native::tests::{GUARD, recording_stream};
use crate::app::inference::success_logging::SuccessExit;
use crate::app::inference::success_logging::tests::recording::SeenSuccesses;
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::passthrough_runtime::PassThroughRuntime;
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::shared_stream::call::SharedSource;
use crate::state::ServerState;
use crate::stream_chunks::StreamItem;

fn streaming(
    fixture: &mut Harness,
    guarded: bool,
    dispatch: Arc<dyn MessagesDispatch>,
) -> (Arc<PassThroughRuntime>, Arc<SeenSuccesses>) {
    let server = &fixture.server;
    let recorded = recording_stream(server, guarded);
    let services = Arc::get_mut(&mut fixture.services).unwrap();
    let pipeline = Arc::get_mut(&mut services.pipeline).unwrap();
    pipeline.calls.dispatch = dispatch;
    pipeline.success = SuccessExit::for_server(server).unwrap();
    pipeline.streams = Arc::new(ProxyMessagesStreams {
        state: Arc::clone(server),
        redactor: Some(Arc::clone(&server.redactor)),
        ptu_cost_attribution: false,
    });
    recorded
}

async fn open(fixture: &Harness, data: &JsonMap) -> Response {
    let mut incoming = request(Method::POST, MESSAGES_PATH, Some(data), true);
    let calls = fixture.server.chat_calls().unwrap();
    incoming.extensions_mut().insert(Arc::clone(&calls.counter));
    let response = fixture.router().oneshot(incoming).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response
}

async fn native(fixture: &Harness) -> Response {
    let provider = serve_each(vec![stream_reply(&format!("{HEAD}{TAIL}"))]).unwrap();
    let mut data = messages_body(Some(true));
    let base = format!("http://{}", provider.address);
    data.insert(
        "model".to_owned(),
        JsonValue::String(format!("anthropic/{MODEL}")),
    );
    data.insert("api_base".to_owned(), JsonValue::String(base));
    data.insert("api_key".to_owned(), JsonValue::from("sk-provider"));
    let response = open(fixture, &data).await;
    assert!(last_request(provider).await.body.contains(MODEL));
    response
}

#[rstest]
#[case::post_call(true)]
#[case::immediate(false)]
#[tokio::test]
async fn stream_deferred_success_at_eof(#[case] guarded: bool) {
    let mut fixture = fixture();
    let dispatch = Arc::new(gateway(&fixture.server));
    let (runtime, seen) = streaming(&mut fixture, guarded, dispatch);
    let response = native(&fixture).await;
    assert!(seen.logged().is_empty());
    let bytes = to_bytes(response.into_body(), 65_536).await.unwrap();
    assert!(str::from_utf8(&bytes).unwrap().contains("message_stop"));
    drain_tasks(&fixture.server).await;
    runtime.stop_workers().await;
    let rows = seen.logged();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].call_id, CALL_ID);
    if guarded {
        assert_eq!(rows[0].guardrails, [GUARD]);
        assert_eq!(runtime.messages_worker.stats().accepted, 0);
        assert_eq!(runtime.worker.stats().accepted, 1);
    } else {
        assert!(rows[0].guardrails.is_empty());
        assert_eq!(runtime.messages_worker.stats().accepted, 1);
    }
}

#[rstest]
#[case::post_call(true)]
#[case::immediate(false)]
#[tokio::test]
async fn stream_deferred_disconnect_bills_immediately(#[case] guarded: bool) {
    let mut fixture = fixture();
    let dispatch = Arc::new(gateway(&fixture.server));
    let (runtime, seen) = streaming(&mut fixture, guarded, dispatch);
    let response = native(&fixture).await;
    let stashes = &fixture.server.shared.proxy_logging.dynamic_stashes;
    let _slot = stashes.claim(Some(CALL_ID));
    assert!(!stashes.is_empty());
    assert_eq!(runtime.messages_worker.stats().accepted, 0);
    drop(response);
    assert_eq!(runtime.messages_worker.stats().accepted, 1);
    drain_tasks(&fixture.server).await;
    assert!(stashes.is_empty());
    runtime.stop_workers().await;
    assert_eq!(runtime.worker.stats().accepted, 0);
    let rows = seen.logged();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].call_id, CALL_ID);
    assert!(rows[0].guardrails.is_empty());
}

struct Cached(Arc<ServerState>);

#[async_trait]
impl MessagesDispatch for Cached {
    async fn dispatch(
        &self,
        data: JsonMap,
        logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        let replay = GenericRequest {
            call_type: ANTHROPIC_MESSAGES.to_owned(),
            args: converted(data).unwrap(),
            logging: Some(LoggingHandle {
                state: logging.unwrap(),
                correlation: Arc::default(),
                deferred: Arc::default(),
            }),
            caller: None,
        };
        let events = vec![HEAD.to_owned(), TAIL.to_owned()];
        let mut cached = from_events(&self.0, replay, events);
        let items = async_stream::stream! {
            while let Some(bytes) = cached.next_chunk().await.unwrap() {
                yield Ok(StreamItem::Bytes(Bytes::from(bytes)));
            }
        };
        Ok(MessagesOutcome::Stream {
            source: SharedSource {
                items: Box::pin(items),
                snapshot: None,
                buffered: None,
            },
            hidden: JsonMap::new(),
        })
    }
}

#[tokio::test]
async fn stream_deferred_cached_replay() {
    let mut fixture = fixture();
    let dispatch = Arc::new(Cached(Arc::clone(&fixture.server)));
    let (runtime, seen) = streaming(&mut fixture, true, dispatch);
    let mut data = messages_body(Some(true));
    data.insert(
        "model".to_owned(),
        JsonValue::String(format!("anthropic/{MODEL}")),
    );
    let response = open(&fixture, &data).await;
    let bytes = to_bytes(response.into_body(), 65_536).await.unwrap();
    assert!(str::from_utf8(&bytes).unwrap().contains("message_stop"));
    drain_tasks(&fixture.server).await;
    runtime.stop_workers().await;
    assert_eq!(runtime.messages_worker.stats().accepted, 0);
    assert_eq!(runtime.worker.stats().accepted, 1);
    let rows = seen.logged();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].guardrails, [GUARD]);
    assert_eq!(rows[0].cache_hit, Some(true));
}

struct Bridge;

#[async_trait]
impl MessagesDispatch for Bridge {
    async fn dispatch(
        &self,
        _data: JsonMap,
        logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        let state = logging.unwrap();
        let items = async_stream::stream! {
            assert!(state.lock().unwrap().parked.on_complete.is_some());
            yield Ok(StreamItem::Bytes(Bytes::from_static(HEAD.as_bytes())));
            let chat: Json = serde_json::from_str(
                r#"{"id":"chatcmpl-bridge","object":"chat.completion","model":"gpt-4o","choices":[{"index":0,"message":{"role":"assistant","content":"hello world"},"finish_reason":"stop"}]}"#
            ).unwrap();
            assert!(state.lock().unwrap().park_assembled(chat, Some(true)));
            yield Ok(StreamItem::Bytes(Bytes::from_static(TAIL.as_bytes())));
        };
        Ok(MessagesOutcome::Stream {
            source: SharedSource {
                items: Box::pin(items),
                snapshot: None,
                buffered: None,
            },
            hidden: JsonMap::new(),
        })
    }
}

#[tokio::test]
async fn stream_deferred_bridge_arms_before_first_poll() {
    let mut fixture = fixture();
    let (runtime, seen) = streaming(&mut fixture, true, Arc::new(Bridge));
    let response = open(&fixture, &messages_body(Some(true))).await;
    let bytes = to_bytes(response.into_body(), 65_536).await.unwrap();
    assert!(str::from_utf8(&bytes).unwrap().contains("hello world"));
    drain_tasks(&fixture.server).await;
    runtime.stop_workers().await;
    assert_eq!(runtime.worker.stats().accepted, 0);
    let rows = seen.logged();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].call_id, CALL_ID);
    assert_eq!(rows[0].guardrails, [GUARD]);
    assert_eq!(rows[0].cache_hit, Some(true));
}
