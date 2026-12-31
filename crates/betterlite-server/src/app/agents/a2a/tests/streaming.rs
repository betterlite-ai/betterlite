use std::collections::BTreeMap;
use std::error::Error as _;
use std::io::{self, Write};
use std::str::from_utf8;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use betterlite_a2a::completion_bridge::dispatch::BridgeError;
use betterlite_a2a::pydantic_ai_handler::HandlerError;
use betterlite_a2a::pydantic_ai_provider::ProviderError;
use betterlite_a2a::pydantic_ai_submit::error::SubmitError;
use betterlite_a2a::streaming_iterator::DEFAULT_MAX_RETAINED_BYTES;
use betterlite_auth::agent_registry::AgentRegistryApi as _;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::ptu_pricing::PTU_COST_ATTRIBUTION_ENV_VAR;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_proxy::agent_endpoints::a2a_stream::error::{
    MessageError, StreamAbort, StreamError, StreamFailure,
};
use betterlite_proxy::agent_endpoints::a2a_stream::ports::{
    JsonStream, MessageStream, StreamOpen, UpstreamAgentStream as _,
};
use betterlite_server_mcp::agent_endpoints::a2a_routes::stream_hooks::FramedMessages;
use betterlite_test_ports::refused_port::RefusedPort;
use futures_util::{FutureExt as _, StreamExt as _, stream};
use rstest::rstest;
use tower::ServiceExt as _;
use tracing::subscriber::set_default;

use super::{
    MASTER_KEY, PARAMS, RecordingProxyHooks, agent, empty_config, install_hooks_service, json, key,
    keyed_state, route_state, routes, state_for, state_in, with_key_auth,
};
use crate::app::agents::a2a::events::check_history;
use crate::app::agents::a2a_ports::error::{A2aPortError, A2aProviderError};
use crate::app::inference::shared_stream_ports::stream_ptu;
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, HeaderHooks, HookOverrides, PostCallHooks, ProxyCallback, RequestHooks,
    StreamingHooks,
};
use crate::proxy_logging::state::CallbackEntry;
use crate::sse_data_generator::types::StreamHooks as _;
use crate::stream_chunks::{ChunkKind, StreamChunk, StreamItem};

struct Callback(StreamingHooks);

#[async_trait]
impl ProxyCallback for Callback {
    fn overrides(&self) -> HookOverrides {
        HookOverrides {
            streaming: self.0,
            apply_guardrail: false,
            filter_listed_models: false,
            request: RequestHooks::default(),
            post_call: PostCallHooks::default(),
            headers: HeaderHooks::default(),
        }
    }

    fn class_name(&self) -> &str {
        "A2aCallback"
    }

    fn is_base_logger(&self) -> bool {
        false
    }

    fn enforces_request_content(&self) -> bool {
        false
    }

    fn use_native_lifecycle_hooks(&self) -> bool {
        false
    }

    fn guardrail(&self) -> Option<&dyn GuardrailCallback> {
        None
    }
}

#[rstest]
#[case::configured("2.5", Some(Duration::from_millis(2500)))]
#[case::disabled("0", None)]
#[tokio::test]
async fn route_state_uses_the_configured_ping_interval(
    #[case] seconds: &str,
    #[case] expected: Option<Duration>,
) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!(
        "litellm_settings:\n  sse_keepalive_ping_interval_seconds: {seconds}\n"
    ))
    .unwrap();
    let built = route_state(&state_for(&config)).unwrap();
    let interval = built
        .keepalive_seconds
        .map(Duration::try_from_secs_f64)
        .transpose()
        .unwrap();
    assert_eq!(interval, expected);
}

#[rstest]
#[case::iterator(StreamingHooks {chunk:false, iterator:true})]
#[case::chunk(StreamingHooks {chunk:true, iterator:false})]
#[tokio::test]
async fn per_stream_hooks_follow_the_installed_callbacks(#[case] streaming: StreamingHooks) {
    let state = state_for(&empty_config());
    let built = route_state(&state).unwrap();
    let hooks = &built.generator.hooks;
    let callback = CallbackEntry::Built(Arc::new(Callback(streaming)));
    state
        .shared
        .proxy_logging
        .callbacks
        .write()
        .unwrap()
        .push(callback);
    hooks.prepare().await;
    assert_eq!(hooks.needs_iterator_wrap(), streaming.iterator);
    assert_eq!(hooks.needs_per_chunk_hook(), streaming.chunk);
}

#[rstest]
#[case::below_limit("a", true)]
#[case::exact_limit("\u{e9}", true)]
#[case::over_limit("\u{e9}a", false)]
#[tokio::test]
async fn hook_history_is_bounded_in_bytes_before_appending(
    #[case] content: &str,
    #[case] fits: bool,
) {
    assert_eq!(DEFAULT_MAX_RETAINED_BYTES, 0x80_0000_usize);
    let built = route_state(&state_for(&empty_config())).unwrap();
    let history = "a".repeat(DEFAULT_MAX_RETAINED_BYTES.saturating_sub(2));
    let chunk = StreamItem::Chunk(StreamChunk {
        kind: ChunkKind::Plain,
        body: JsonObject::from([("content".to_owned(), Json::Text(content.to_owned()))]),
        hidden: JsonObject::new(),
    });
    let outcome = built
        .generator
        .hooks
        .chunk_hook(chunk.clone(), &key(), &JsonObject::new(), Some(&history))
        .await;
    if fits {
        assert_eq!(outcome.unwrap(), chunk);
    } else {
        assert!(outcome.unwrap_err().message.contains("8388608"));
    }
}

#[rstest]
#[case::attributed("true", true)]
#[case::off("false", false)]
#[case::unset("", false)]
#[tokio::test]
async fn cost_injection_reads_the_live_ptu_setting(#[case] value: &str, #[case] attributed: bool) {
    let mut config = empty_config();
    config.sections.stream_usage_cost.enabled = true;
    let state = state_in(&config, BTreeMap::new());
    state
        .shared
        .live_secrets
        .environment
        .lock()
        .await
        .insert(PTU_COST_ATTRIBUTION_ENV_VAR.to_owned(), value.to_owned());
    assert_eq!(stream_ptu(&state).await, attributed);
    let built = route_state(&state).unwrap();
    {
        let _locked = state.shared.live_secrets.environment.lock().await;
        assert!(built.generator.hooks.prepare().now_or_never().is_none());
    }
    built.generator.hooks.prepare().await;
    let _locked = state.shared.live_secrets.environment.lock().await;
    built.generator.hooks.prepare().now_or_never().unwrap();
    let cost = built.generator.cost.as_ref().unwrap();
    let item = StreamItem::Text("plain".to_owned());
    assert_eq!(cost.inject(item.clone(), "a2a_agent/helper"), item);
}

#[tokio::test]
async fn disabled_cost_injection_does_not_read_secrets() {
    let state = state_for(&empty_config());
    let built = route_state(&state).unwrap();
    let _locked = state.shared.live_secrets.environment.lock().await;
    built.generator.hooks.prepare().now_or_never().unwrap();
    assert!(built.generator.cost.is_none());
}

fn pydantic_open(api_base: Option<String>) -> StreamOpen {
    StreamOpen {
        request_id: json("42"),
        params: serde_json::from_str(PARAMS).unwrap(),
        api_base,
        litellm_params: Some(
            serde_json::from_str(r#"{"custom_llm_provider":"pydantic_ai_agents"}"#).unwrap(),
        ),
        agent_id: Some("bridge".to_owned()),
        metadata: None,
        proxy_server_request: None,
        agent_extra_headers: None,
    }
}

#[tokio::test]
async fn mounted_stream_retains_the_pydantic_provider_error() {
    let built = route_state(&keyed_state()).unwrap();
    let mut messages = built.upstream.source.messages(pydantic_open(None));
    let failure = messages.next().await.unwrap().unwrap_err();
    let MessageError::Bridge(bridge) = &failure else {
        panic!("the Pydantic AI provider needs an API base");
    };
    let BridgeError::Provider(A2aProviderError::PydanticAI(provider)) = bridge else {
        panic!("the failure must identify the provider");
    };
    assert!(matches!(
        **provider,
        ProviderError::Handler(HandlerError::ApiBaseRequired)
    ));
    assert!(
        failure
            .source()
            .unwrap()
            .source()
            .unwrap()
            .is::<A2aProviderError>()
    );
    assert!(messages.next().await.is_none());
}

struct FailedBridge;

impl MessageStream for FailedBridge {
    type Bridge = StreamAbort;

    fn messages(&self, _open: StreamOpen) -> JsonStream<MessageError<Self::Bridge>> {
        let failed = StreamAbort {
            message: "provider failed Traceback (most recent call last): private details"
                .to_owned(),
        };
        stream::iter([Err(MessageError::Bridge(failed))]).boxed()
    }
}

#[tokio::test]
async fn bridge_framing_redacts_before_the_generator_logs_the_failure() {
    let state = keyed_state();
    let upstream = FramedMessages {
        source: FailedBridge,
        redactor: Arc::clone(&state.redactor),
    };
    let open = StreamOpen {
        request_id: json("1"),
        params: serde_json::from_str(PARAMS).unwrap(),
        api_base: None,
        litellm_params: None,
        agent_id: None,
        metadata: None,
        proxy_server_request: None,
        agent_extra_headers: None,
    };
    let mut frames = upstream.stream(open);
    let StreamError::Framed(StreamFailure::Failed { message }) =
        frames.next().await.unwrap().unwrap_err()
    else {
        panic!("raised errors must stay on the generator's failure path");
    };
    assert_eq!(message, "provider failed");
    assert!(frames.next().await.is_none());
}

fn bridge_request(id: &str) -> Request<Body> {
    Request::post("/a2a/bridge")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {MASTER_KEY}"))
        .body(Body::from(format!(
            r#"{{"jsonrpc":"2.0","id":"{id}","method":"message/stream","params":{PARAMS}}}"#
        )))
        .unwrap()
}

#[tokio::test]
async fn message_stream_bridge_failure_runs_the_failure_hook_once() {
    let state = keyed_state();
    let hooks = Arc::new(RecordingProxyHooks::default());
    let configured = r#"{"agent_id":"bridge","agent_name":"bridged","agent_card_params":{"name":"bridged"},"litellm_params":{"custom_llm_provider":"openai","model":123}}"#;
    state
        .shared
        .agents
        .registry
        .register_agent(agent(configured));
    let application = with_key_auth(routes(&state), &state);
    install_hooks_service(
        &state.shared.proxy_logging,
        Arc::<RecordingProxyHooks>::clone(&hooks),
    );
    let response = application
        .oneshot(bridge_request("stream-id"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut frames = response.into_body().into_data_stream();
    let frame = frames.next().await.unwrap().unwrap();
    let payload = from_utf8(&frame).unwrap().strip_prefix("data: ").unwrap();
    let answer = json(payload);
    assert_eq!(answer["id"], "stream-id");
    assert_eq!(answer["error"]["code"], -32_603_i64);
    assert!(
        answer["error"]["message"]
            .as_str()
            .unwrap()
            .contains("model")
    );
    assert!(frames.next().await.is_none());
    assert_eq!(hooks.calls().failures, 1);
}

#[derive(Clone, Default)]
struct CapturedLog(Arc<Mutex<Vec<u8>>>);

impl Write for CapturedLog {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn a_failed_bridge_connection_keeps_the_url_credential_out_of_debug() {
    let closed = RefusedPort::bind().unwrap();
    let address = closed.address;
    let secret = "sk-url-credential-7";
    let url = format!("http://{address}/agent?api_key={secret}");
    let built = route_state(&keyed_state()).unwrap();
    let mut messages = built.upstream.source.messages(pydantic_open(Some(url)));
    let failure = messages.next().await.unwrap().unwrap_err();
    let MessageError::Bridge(BridgeError::Provider(A2aProviderError::PydanticAI(provider))) =
        &failure
    else {
        panic!("the connection failure must reach the Pydantic AI provider");
    };
    assert!(matches!(
        **provider,
        ProviderError::Handler(HandlerError::Submit(SubmitError::Transport(
            A2aPortError::Transport(_)
        )))
    ));
    let debug = format!("{failure:?}");
    assert!(!debug.contains(secret));
    assert_eq!(debug, "MessageError::Bridge");
    assert!(
        failure
            .source()
            .unwrap()
            .source()
            .unwrap()
            .is::<A2aProviderError>()
    );
}

#[tokio::test]
async fn a_failed_bridge_connection_keeps_the_url_credential_out_of_logs_and_frames() {
    let closed = RefusedPort::bind().unwrap();
    let address = closed.address;
    let secret = "sk-url-credential-7";
    let state = keyed_state();
    let configured = format!(
        r#"{{"agent_id":"bridge","agent_name":"bridged","agent_card_params":{{"name":"bridged","url":"http://{address}/agent?api_key={secret}"}},"litellm_params":{{"custom_llm_provider":"pydantic_ai_agents"}}}}"#
    );
    state
        .shared
        .agents
        .registry
        .register_agent(agent(&configured));
    let log = CapturedLog::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let guard = set_default(subscriber);
    let response = with_key_auth(routes(&state), &state)
        .oneshot(bridge_request("leak-id"))
        .await
        .unwrap();
    let frames: Vec<_> = response.into_body().into_data_stream().collect().await;
    drop(guard);
    let [Ok(frame)] = frames.as_slice() else {
        panic!("a failed bridge connection answers one frame");
    };
    let text = from_utf8(frame).unwrap();
    let answer = json(text.strip_prefix("data: ").unwrap());
    assert_eq!(answer["error"]["code"], -32_603_i64);
    assert!(!text.contains(secret));
    let bytes = log.0.lock().unwrap();
    let logged = from_utf8(&bytes).unwrap();
    assert!(logged.contains("Exception occurred"));
    assert!(!logged.contains(secret));
}

#[rstest]
#[case::absent(ChunkKind::Plain, "{}", 0)]
#[case::null(ChunkKind::Event, r#"{"content":null}"#, 0)]
#[case::array(ChunkKind::Plain, r#"{"content":[1]}"#, 3)]
#[case::full(
    ChunkKind::ModelFull,
    r#"{"choices":[{"message":{"content":"hi"}}]}"#,
    2
)]
#[case::partial(
    ChunkKind::ModelStream,
    r#"{"choices":[{"delta":{"content":"hi"}}]}"#,
    2
)]
fn hook_history_counts_the_edited_chunk_shape(
    #[case] kind: ChunkKind,
    #[case] json: &str,
    #[case] bytes: usize,
) {
    let chunk = StreamItem::Chunk(StreamChunk {
        kind,
        body: serde_json::from_str(json).unwrap(),
        hidden: JsonObject::new(),
    });
    let exact = DEFAULT_MAX_RETAINED_BYTES.saturating_sub(bytes);
    check_history(&chunk, exact).unwrap();
    if bytes > 0 {
        check_history(&chunk, exact.saturating_add(1)).unwrap_err();
    }
}

#[rstest]
#[case::message("message/stream")]
#[case::v1("SendStreamingMessage")]
#[case::subscription("tasks/resubscribe")]
#[tokio::test]
async fn streams_relay_agentcore_error_events_unchanged(#[case] method: &str) {
    let state = state_for(&empty_config());
    let built = route_state(&state).unwrap();
    let iterator = StreamingHooks {
        chunk: false,
        iterator: true,
    };
    let callback = CallbackEntry::Built(Arc::new(Callback(iterator)));
    state
        .shared
        .proxy_logging
        .callbacks
        .write()
        .unwrap()
        .push(callback);
    built.generator.hooks.prepare().await;
    assert!(built.generator.hooks.needs_iterator_wrap());
    let data = JsonObject::from([("method".to_owned(), Json::Text(method.to_owned()))]);
    let body = r#"{"jsonrpc":"2.0","id":"agentcore-7","error":{"code":-32603,"message":"provider failed","data":{"retryable":false}}}"#;
    let event = StreamItem::Chunk(StreamChunk {
        kind: ChunkKind::Plain,
        body: serde_json::from_str(body).unwrap(),
        hidden: JsonObject::new(),
    });
    let items = stream::iter([Ok(event.clone())]).boxed();
    let mut wrapped = built.generator.hooks.wrap_iterator(items, &key(), &data);
    assert_eq!(wrapped.next().await.unwrap().unwrap(), event);
}
