#![cfg(test)]

use std::future::IntoFuture as _;
use std::future::ready;
use std::io;
use std::net::SocketAddr;
use std::str;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::guardrails::streaming_rewrite::traits::UserApiKey;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_base::settings::GuardrailSettings;
use betterlite_guardrails::guardrail_deployment::markers::PreCallToken;
use betterlite_guardrails::guardrail_message_scope::{Object, StreamItem};
use betterlite_guardrails::guardrail_registry::callback::CallbackScoping;
use betterlite_guardrails::tool_permission::types::{mapping_value, object_list};
use futures_util::{FutureExt as _, StreamExt as _, stream};
use rstest::rstest;
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::sync::mpsc::Sender;
use tokio::task::{JoinSet, yield_now};

use super::bridge::unix_seconds;
use crate::guardrail_dispatch::callback::LiveCallback;
use crate::guardrail_dispatch::classes::GuardrailClasses;
use crate::guardrail_dispatch::live::LiveGuardrail;
use crate::guardrail_dispatch::stream::VendorStream;
use crate::guardrail_dispatch::tests::test_ports::{ports, stream_parts};
use crate::guardrail_dispatch::tests::{install, runtime};
use crate::guardrail_dispatch::vendor_hook::{HookFuture, VendorHook};
use crate::guardrails::callback_caps::caps::IteratorKind;
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback as _, HeaderHooks, HookOverrides, PostCallHooks, ProxyCallback as _,
    RequestHooks, StreamingHooks,
};
use crate::guardrails::proxy_stream_wrapper::env::{ItemStream, IteratorCall};
use crate::guardrails::proxy_stream_wrapper::error::{StreamWrapError, UpstreamError};
use crate::guardrails::responses_translation::block_events::guardrail_json::to_guardrail;
use crate::guardrails::unified_stream::StreamOutput;
use crate::guardrails::unified_stream::error::StreamLoopError;
use crate::guardrails::unified_stream_hook::error::StreamHookError;

const TOOL_RULES: &str = r#"{"guardrail":"tool_permission","mode":["pre_call","post_call"],"default_on":true,"default_action":"deny","on_disallowed_action":"rewrite","rules":[{"id":"block-shell","decision":"deny","tool_name":"shell"},{"id":"allow-read","decision":"allow","tool_name":"read"}]}"#;
const PRESIDIO_OFFLINE: &str = r#"{"guardrail":"presidio","mode":"pre_call","default_on":true,"presidio_filter_scope":"output","presidio_analyzer_api_base":"https://presidio.invalid/","presidio_anonymizer_api_base":"https://presidio.invalid/"}"#;
const OPENAI_TOOL_CHUNKS: [&str; 3] = [
    r#"{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1700000000,"model":"gpt-test","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"shell","arguments":""}}]},"finish_reason":null}]}"#,
    r#"{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1700000000,"model":"gpt-test","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{}"}}]},"finish_reason":null}]}"#,
    r#"{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1700000000,"model":"gpt-test","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
];
const OPENAI_TEXT_CHUNKS: [&str; 2] = [
    r#"{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1700000000,"model":"gpt-test","choices":[{"index":0,"delta":{"role":"assistant","content":"Hello "},"finish_reason":null}]}"#,
    r#"{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1700000000,"model":"gpt-test","choices":[{"index":0,"delta":{"content":"Alice"},"finish_reason":"stop"}]}"#,
];
const ANTHROPIC_TEXT_START: &str =
    r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#;

type Outputs = Vec<Result<StreamOutput, StreamHookError<StreamWrapError>>>;

// What the vendor saw when its iterator started: the caller's key and the request data
type Seen = Arc<Mutex<Vec<(UserApiKey, Object)>>>;

type Writer = Arc<Mutex<Option<Sender<StreamItem>>>>;

// What the scripted vendor's iterator does with the stream
enum Script {
    // upper-cases every text item, and fails once it has written `block_after` items
    Shout {
        seen: Seen,
        block_after: Option<usize>,
    },
    // hands its output to the test and returns at once, so what the test writes later still reaches the client
    HandOff(Writer),
    // closes its output, reads the input to its end, and stays pending twice before it blocks
    LateBlock,
}

struct Scripted(Script);

impl VendorHook for Scripted {
    fn class_name(&self) -> &'static str {
        "ScriptedGuardrail"
    }

    fn overrides(&self) -> HookOverrides {
        HookOverrides {
            apply_guardrail: true,
            filter_listed_models: false,
            request: RequestHooks::default(),
            post_call: PostCallHooks::default(),
            headers: HeaderHooks::default(),
            streaming: StreamingHooks {
                chunk: false,
                iterator: true,
            },
        }
    }

    fn streaming_iterator<'call>(
        &'call self,
        stream: VendorStream<'call>,
    ) -> HookFuture<'call, Option<VendorStream<'call>>> {
        match &self.0 {
            Script::Shout { seen, block_after } => Box::pin(shout_all(seen, *block_after, stream)),
            Script::HandOff(writer) => {
                *writer.lock().unwrap_or_else(PoisonError::into_inner) = Some(stream.output);
                Box::pin(ready(Ok(None)))
            }
            Script::LateBlock => Box::pin(block_late(stream)),
        }
    }

    fn apply_guardrail<'call>(
        &'call self,
        mut inputs: GuardrailApiInputs,
        data: &'call mut Object,
        _input_type: GuardrailInputType,
        _log: Option<&'call mut GuardrailLogTarget>,
    ) -> HookFuture<'call, GuardrailApiInputs> {
        Box::pin(async move {
            data.insert("applied".to_owned(), GuardrailValue::Boolean(true));
            inputs.texts = Some(vec!["REWRITTEN".to_owned()]);
            Ok(inputs)
        })
    }
}

async fn shout_all<'call>(
    seen: &'call Seen,
    block_after: Option<usize>,
    mut stream: VendorStream<'call>,
) -> Result<Option<VendorStream<'call>>, GuardrailFailure> {
    let first_look = (stream.key.clone(), stream.data.clone());
    seen.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(first_look);
    stream
        .data
        .insert("vendor_ran".to_owned(), GuardrailValue::Boolean(true));
    let mut written = 0_usize;
    while let Some(item) = stream.input.recv().await {
        if Some(written) == block_after {
            return Err(GuardrailFailure::Http {
                status: 400,
                detail: "blocked by the vendor".to_owned(),
            });
        }
        stream.output.send(shout(item)).await.unwrap();
        written = written.saturating_add(1);
    }
    Ok(None)
}

async fn block_late(
    mut stream: VendorStream<'_>,
) -> Result<Option<VendorStream<'_>>, GuardrailFailure> {
    drop(stream.output);
    while stream.input.recv().await.is_some() {}
    yield_now().await;
    yield_now().await;
    Err(GuardrailFailure::Other("blocked late".to_owned()))
}

// Keeps the default iterator, which hands the stream back unread
struct Declining;

impl VendorHook for Declining {
    fn class_name(&self) -> &'static str {
        "DecliningGuardrail"
    }

    fn overrides(&self) -> HookOverrides {
        HookOverrides::default()
    }
}

fn shout(item: StreamItem) -> StreamItem {
    if let StreamItem::Json(GuardrailValue::Text(text)) = &item {
        return StreamItem::Json(GuardrailValue::Text(text.to_uppercase()));
    }
    item
}

fn named_base(name: &str, mask_response_content: bool) -> Arc<GuardrailBase> {
    let mut base = GuardrailBase::new(GuardrailSettings::default(), false).unwrap();
    base.settings.guardrail_name = Some(name.to_owned());
    base.settings.mask_response_content = mask_response_content;
    Arc::new(base)
}

fn live_callback(live: Arc<LiveGuardrail>, base: Arc<GuardrailBase>) -> LiveCallback {
    LiveCallback {
        live,
        base,
        token: PreCallToken("bridge".to_owned()),
        scoping: CallbackScoping::default(),
        stream_parts: stream_parts(),
    }
}

async fn installed_callback(id: &str, params: &str) -> LiveCallback {
    let (held, store) = runtime(ports());
    install(&held, id, params).await;
    let classes = GuardrailClasses::new(held, store);
    let live = classes.live(id).await.expect("the guardrail is live");
    live_callback(live, named_base(id, false))
}

fn shouting(block_after: Option<usize>) -> (LiveCallback, Seen) {
    let seen = Seen::default();
    let hook = Scripted(Script::Shout {
        seen: Arc::clone(&seen),
        block_after,
    });
    let live = Arc::new(LiveGuardrail::Vendor(Box::new(hook)));
    (live_callback(live, named_base("shouting", false)), seen)
}

fn text(value: &str) -> StreamItem {
    StreamItem::Json(GuardrailValue::Text(value.to_owned()))
}

fn texts(values: &[&str]) -> Vec<StreamItem> {
    values.iter().copied().map(text).collect()
}

fn source(items: Vec<Result<StreamItem, StreamWrapError>>) -> ItemStream<'static> {
    Box::pin(stream::iter(items))
}

fn caller() -> UserApiKey {
    UserApiKey::from([(
        "api_key".to_owned(),
        GuardrailValue::Text("hashed-key".to_owned()),
    )])
}

async fn run_hook(
    callback: &LiveCallback,
    items: Vec<Result<StreamItem, StreamWrapError>>,
    data: &mut Object,
) -> Outputs {
    let key = caller();
    let call = IteratorCall {
        user_api_key_dict: &key,
        request_data: data,
        kind: IteratorKind::Override,
        buffer_until_moderated_default: true,
    };
    callback.iterator_hook(source(items), call).collect().await
}

fn items_of(outputs: &[Result<StreamOutput, StreamHookError<StreamWrapError>>]) -> Vec<StreamItem> {
    outputs
        .iter()
        .filter_map(|output| match output {
            Ok(StreamOutput::Item(item)) => Some(item.clone()),
            Ok(StreamOutput::BlockChunks(_)) | Err(_) => None,
        })
        .collect()
}

fn object(source: &str) -> Object {
    let parsed: JsonValue = serde_json::from_str(source).expect("valid JSON");
    let GuardrailValue::Object(fields) = to_guardrail(&parsed) else {
        panic!("expected a JSON object");
    };
    fields
}

fn json_item(source: &str) -> StreamItem {
    StreamItem::Json(GuardrailValue::Object(object(source)))
}

fn single_chunk(outputs: &Outputs) -> Object {
    let items = items_of(outputs);
    let [StreamItem::Json(GuardrailValue::Object(chunk))] = items.as_slice() else {
        panic!("expected one JSON chunk: {items:?}");
    };
    chunk.clone()
}

fn first_choice(chunk: &Object) -> &GuardrailValue {
    let Some(GuardrailValue::Array(choices)) = chunk.get("choices") else {
        panic!("expected choices");
    };
    let Some(choice) = choices.first() else {
        panic!("expected a choice");
    };
    choice
}

fn sse_frames(frames: &[String]) -> String {
    let mut stream = String::new();
    for data in frames {
        stream.push_str("data: ");
        stream.push_str(data);
        stream.push_str("\n\n");
    }
    stream
}

fn anthropic_stream(block_start: &str, delta: &str, stop_reason: &str) -> String {
    let frames = vec![
        r#"{"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-test","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":10,"output_tokens":1}}}"#.to_owned(),
        block_start.to_owned(),
        delta.to_owned(),
        r#"{"type":"content_block_stop","index":0}"#.to_owned(),
        format!(
            r#"{{"type":"message_delta","delta":{{"stop_reason":"{stop_reason}","stop_sequence":null}},"usage":{{"output_tokens":5}}}}"#
        ),
        r#"{"type":"message_stop"}"#.to_owned(),
    ];
    sse_frames(&frames)
}

fn anthropic_text_stream(value: &str) -> String {
    let quoted = serde_json::to_string(value).expect("a JSON string");
    let delta = format!(
        r#"{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":{quoted}}}}}"#
    );
    anthropic_stream(ANTHROPIC_TEXT_START, &delta, "end_turn")
}

fn emitted_bytes(items: &[StreamItem]) -> String {
    let mut emitted = String::new();
    for item in items {
        if let StreamItem::Bytes(bytes) = item {
            emitted.push_str(str::from_utf8(bytes).expect("UTF-8 SSE bytes"));
        }
    }
    emitted
}

#[derive(Deserialize)]
struct AnalyzeRequest {
    text: String,
}

#[derive(Serialize)]
struct AnalyzedEntity {
    entity_type: &'static str,
    start: usize,
    end: usize,
    score: f64,
}

#[derive(Deserialize)]
struct AnonymizeRequest {
    text: String,
}

#[derive(Serialize)]
struct AnonymizedItem {
    entity_type: &'static str,
}

const fn person() -> AnonymizedItem {
    AnonymizedItem {
        entity_type: "PERSON",
    }
}

#[derive(Serialize)]
struct AnonymizeReply {
    text: String,
    items: Vec<AnonymizedItem>,
}

async fn probe_analyze(
    State(seen): State<Arc<Mutex<Vec<String>>>>,
    Json(request): Json<AnalyzeRequest>,
) -> Json<Vec<AnalyzedEntity>> {
    seen.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(request.text.clone());
    if request.text == "Hello Alice" {
        Json(vec![AnalyzedEntity {
            entity_type: "PERSON",
            start: 6_usize,
            end: 11_usize,
            score: 0.5_f64,
        }])
    } else {
        Json(Vec::new())
    }
}

async fn probe_anonymize(Json(request): Json<AnonymizeRequest>) -> Json<AnonymizeReply> {
    Json(AnonymizeReply {
        text: mask_text(&request.text),
        items: vec![person()],
    })
}

fn mask_text(text: &str) -> String {
    if text == "Hello Alice" {
        "Hello <PERSON>".to_owned()
    } else {
        text.to_owned()
    }
}

struct ProbeServer {
    address: SocketAddr,
    seen: Arc<Mutex<Vec<String>>>,
    server: JoinSet<io::Result<()>>,
}

async fn probe_server() -> ProbeServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let app = Router::new()
        .route("/analyze", post(probe_analyze))
        .route("/anonymize", post(probe_anonymize))
        .with_state(Arc::clone(&seen));
    let mut server = JoinSet::new();
    server.spawn(axum::serve(listener, app).into_future());
    ProbeServer {
        address,
        seen,
        server,
    }
}

fn presidio_params(address: SocketAddr) -> String {
    let base = format!("http://{address}");
    format!(
        r#"{{"guardrail":"presidio","mode":"pre_call","default_on":true,"presidio_filter_scope":"output","presidio_analyzer_api_base":"{base}","presidio_anonymizer_api_base":"{base}"}}"#
    )
}

fn analyzed(probe: &ProbeServer) -> Vec<String> {
    probe
        .seen
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

#[test]
fn bridge_unix_seconds_returns_the_current_time() {
    let before = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after the unix epoch")
        .as_secs();
    let seconds = unix_seconds();
    let after = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after the unix epoch")
        .as_secs();
    let lowest = i64::try_from(before).expect("the current time fits in i64");
    let highest = i64::try_from(after).expect("the current time fits in i64");
    assert!(
        (lowest..=highest).contains(&seconds),
        "{seconds} is outside {lowest}..={highest}"
    );
}

#[tokio::test]
async fn bridge_vendor_rewrites_every_item() {
    let (callback, _seen) = shouting(None);
    let items = texts(&["one", "two", "three", "four"]);
    let outputs = run_hook(
        &callback,
        items.into_iter().map(Ok).collect(),
        &mut Object::new(),
    )
    .await;
    assert_eq!(outputs.len(), 4);
    assert_eq!(items_of(&outputs), texts(&["ONE", "TWO", "THREE", "FOUR"]));
}

#[tokio::test]
async fn bridge_vendor_block_ends_the_stream_after_what_it_wrote() {
    let (callback, _seen) = shouting(Some(2));
    let items = texts(&["one", "two", "three", "four"]);
    let outputs = run_hook(
        &callback,
        items.into_iter().map(Ok).collect(),
        &mut Object::new(),
    )
    .await;
    assert_eq!(outputs.len(), 3);
    assert_eq!(items_of(&outputs), texts(&["ONE", "TWO"]));
    let Some(Err(StreamHookError::Loop(StreamLoopError::Guardrail { source }))) = outputs.last()
    else {
        panic!("the stream did not end with the vendor's failure: {outputs:?}");
    };
    assert_eq!(
        source,
        &GuardrailFailure::Http {
            status: 400,
            detail: "blocked by the vendor".to_owned(),
        }
    );
}

#[tokio::test]
async fn bridge_vendor_reads_the_key_and_writes_the_request_data() {
    let (callback, seen) = shouting(None);
    let mut data = Object::from([("model".to_owned(), GuardrailValue::Text("gpt".to_owned()))]);
    let outputs = run_hook(&callback, vec![Ok(text("hi"))], &mut data).await;
    assert_eq!(items_of(&outputs), texts(&["HI"]));
    let recorded = seen.lock().unwrap_or_else(PoisonError::into_inner).clone();
    let expected_data =
        Object::from([("model".to_owned(), GuardrailValue::Text("gpt".to_owned()))]);
    assert_eq!(recorded, vec![(caller(), expected_data)]);
    assert_eq!(data.get("vendor_ran"), Some(&GuardrailValue::Boolean(true)));
}

#[tokio::test]
async fn bridge_declining_vendor_passes_every_item_through() {
    let live = Arc::new(LiveGuardrail::Vendor(Box::new(Declining)));
    let callback = live_callback(live, named_base("declining", false));
    let items = texts(&["a", "b", "c", "d", "e"]);
    let sent = items.clone().into_iter().map(Ok).collect();
    let outputs = run_hook(&callback, sent, &mut Object::new()).await;
    assert_eq!(outputs.len(), 5);
    assert_eq!(items_of(&outputs), items);
}

#[tokio::test]
async fn bridge_declining_vendor_keeps_an_upstream_failure_last() {
    let live = Arc::new(LiveGuardrail::Vendor(Box::new(Declining)));
    let callback = live_callback(live, named_base("declining", false));
    let upstream = StreamWrapError::from(UpstreamError {
        message: "provider down".to_owned(),
    });
    let sent = vec![Ok(text("a")), Ok(text("b")), Err(upstream)];
    let outputs = run_hook(&callback, sent, &mut Object::new()).await;
    assert_eq!(items_of(&outputs), texts(&["a", "b"]));
    assert_eq!(outputs.len(), 3);
    let Some(Err(StreamHookError::Loop(StreamLoopError::Source { source }))) = outputs.last()
    else {
        panic!("the upstream failure did not end the stream: {outputs:?}");
    };
    assert_eq!(source.to_string(), "provider down");
}

#[tokio::test]
async fn bridge_upstream_failure_stops_the_vendor() {
    let (callback, _seen) = shouting(None);
    let upstream = StreamWrapError::from(UpstreamError {
        message: "provider down".to_owned(),
    });
    let outputs = run_hook(&callback, vec![Err(upstream)], &mut Object::new()).await;
    assert_eq!(outputs.len(), 1);
    let Some(Err(StreamHookError::Loop(StreamLoopError::Source { source }))) = outputs.first()
    else {
        panic!("the upstream failure did not reach the client: {outputs:?}");
    };
    assert_eq!(source.to_string(), "provider down");
}

#[tokio::test]
async fn bridge_tool_permission_denies_streamed_tool_call() {
    let callback = installed_callback("tools", TOOL_RULES).await;
    let outputs = run_hook(
        &callback,
        OPENAI_TOOL_CHUNKS
            .into_iter()
            .map(json_item)
            .map(Ok)
            .collect(),
        &mut Object::new(),
    )
    .await;
    let chunk = single_chunk(&outputs);
    assert_eq!(
        chunk.get("id"),
        Some(&GuardrailValue::Text("chatcmpl-1".to_owned()))
    );
    assert_eq!(
        chunk.get("object"),
        Some(&GuardrailValue::Text("chat.completion.chunk".to_owned()))
    );
    let choice = first_choice(&chunk);
    assert_eq!(
        mapping_value(choice, "finish_reason"),
        Some(&GuardrailValue::Text("stop".to_owned()))
    );
    let delta = mapping_value(choice, "delta").expect("delta");
    assert_eq!(
        mapping_value(delta, "tool_calls"),
        Some(&GuardrailValue::Null)
    );
    assert_eq!(
        mapping_value(delta, "content"),
        Some(&GuardrailValue::Text(
            "Permission denied: Tool 'shell' denied by rule 'block-shell' (Rule: block-shell)"
                .to_owned()
        ))
    );
}

#[tokio::test]
async fn bridge_tool_permission_streams_allowed_tool_call_unchanged() {
    let callback = installed_callback("tools", TOOL_RULES).await;
    let stream = anthropic_stream(
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_0","name":"read","input":{}}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"cmd\":\"ls\"}"}}"#,
        "tool_use",
    );
    let outputs = run_hook(
        &callback,
        vec![Ok(StreamItem::Bytes(stream.clone().into_bytes()))],
        &mut Object::new(),
    )
    .await;
    assert_eq!(
        items_of(&outputs),
        vec![StreamItem::Bytes(stream.into_bytes())]
    );
}

#[tokio::test]
async fn bridge_tool_permission_upstream_failure_is_the_source_error() {
    let callback = installed_callback("tools", TOOL_RULES).await;
    let upstream = StreamWrapError::from(UpstreamError {
        message: "provider down".to_owned(),
    });
    let outputs = run_hook(&callback, vec![Err(upstream)], &mut Object::new()).await;
    assert_eq!(outputs.len(), 1);
    let Some(Err(StreamHookError::Loop(StreamLoopError::Source { source }))) = outputs.first()
    else {
        panic!("the upstream failure did not reach the client: {outputs:?}");
    };
    assert_eq!(source.to_string(), "provider down");
}

#[tokio::test]
async fn bridge_tool_permission_hook_failure_is_a_guardrail_error() {
    let params = TOOL_RULES.replace("rewrite", "block");
    let callback = installed_callback("tools", &params).await;
    let outputs = run_hook(
        &callback,
        OPENAI_TOOL_CHUNKS
            .into_iter()
            .map(json_item)
            .map(Ok)
            .collect(),
        &mut Object::new(),
    )
    .await;
    assert_eq!(outputs.len(), 1);
    let Some(Err(StreamHookError::Loop(StreamLoopError::Guardrail { source }))) = outputs.first()
    else {
        panic!("the hook failure did not reach the client: {outputs:?}");
    };
    assert!(
        matches!(
            source,
            GuardrailFailure::GuardrailRaised {
                blocked_content: true,
                status_code: 400,
                ..
            }
        ),
        "unexpected failure: {source:?}"
    );
}

#[tokio::test]
async fn bridge_presidio_masks_entity_in_openai_stream() {
    let mut probe = probe_server().await;
    let params = presidio_params(probe.address);
    let callback = installed_callback("pii", &params).await;
    let mut data = object(r#"{"messages":[{"role":"user","content":"hi"}]}"#);
    let outputs = run_hook(
        &callback,
        OPENAI_TEXT_CHUNKS
            .into_iter()
            .map(json_item)
            .map(Ok)
            .collect(),
        &mut data,
    )
    .await;
    let chunk = single_chunk(&outputs);
    assert_eq!(
        chunk.get("id"),
        Some(&GuardrailValue::Text("chatcmpl-1".to_owned()))
    );
    assert_eq!(
        chunk.get("object"),
        Some(&GuardrailValue::Text("chat.completion.chunk".to_owned()))
    );
    let choice = first_choice(&chunk);
    assert_eq!(
        mapping_value(choice, "finish_reason"),
        Some(&GuardrailValue::Text("stop".to_owned()))
    );
    let delta = mapping_value(choice, "delta").expect("delta");
    assert_eq!(
        mapping_value(delta, "content"),
        Some(&GuardrailValue::Text("Hello <PERSON>".to_owned()))
    );
    let choices = chunk.get("choices").and_then(object_list);
    assert_eq!(choices.map(<[_]>::len), Some(1_usize));
    assert_eq!(analyzed(&probe), vec!["Hello Alice".to_owned()]);
    probe.server.shutdown().await;
}

#[tokio::test]
async fn bridge_presidio_masks_entity_in_anthropic_sse_stream() {
    let mut probe = probe_server().await;
    let params = presidio_params(probe.address);
    let callback = installed_callback("pii", &params).await;
    let mut data = object(r#"{"messages":[{"role":"user","content":"hi"}]}"#);
    let stream = anthropic_text_stream("Hello Alice");
    let outputs = run_hook(
        &callback,
        vec![Ok(StreamItem::Bytes(stream.into_bytes()))],
        &mut data,
    )
    .await;
    let emitted = emitted_bytes(&items_of(&outputs));
    assert!(emitted.contains("Hello <PERSON>"), "{emitted}");
    assert!(emitted.contains("msg_1"), "{emitted}");
    assert!(emitted.contains("claude-test"), "{emitted}");
    assert!(!emitted.contains("Alice"), "{emitted}");
    assert_eq!(analyzed(&probe), vec!["Hello Alice".to_owned()]);
    probe.server.shutdown().await;
}

#[tokio::test]
async fn bridge_presidio_relays_stream_with_nothing_to_mask() {
    let mut probe = probe_server().await;
    let params = presidio_params(probe.address);
    let callback = installed_callback("pii", &params).await;
    let mut data = object(r#"{"messages":[{"role":"user","content":"hi"}]}"#);
    let stream = anthropic_text_stream("Hello Bob");
    let sent = StreamItem::Bytes(stream.into_bytes());
    let outputs = run_hook(&callback, vec![Ok(sent.clone())], &mut data).await;
    assert_eq!(items_of(&outputs), vec![sent]);
    assert_eq!(analyzed(&probe), vec!["Hello Bob".to_owned()]);
    probe.server.shutdown().await;
}

#[tokio::test]
async fn bridge_presidio_passes_non_chat_events_through() {
    let mut probe = probe_server().await;
    let params = presidio_params(probe.address);
    let callback = installed_callback("pii", &params).await;
    let mut data = object(r#"{"messages":[{"role":"user","content":"hi"}]}"#);
    let event = r#"{"id":"chatcmpl-nonstream","object":"chat.completion","created":1700000000,"model":"gpt-test","choices":[{"index":0,"delta":{"role":"assistant","content":"Hello Alice"},"finish_reason":"stop"}]}"#;
    let outputs = run_hook(&callback, vec![Ok(json_item(event))], &mut data).await;
    assert_eq!(items_of(&outputs), vec![json_item(event)]);
    let seen = analyzed(&probe);
    assert!(seen.is_empty(), "{seen:?}");
    probe.server.shutdown().await;
}

#[tokio::test]
async fn bridge_presidio_upstream_failure_is_the_source_error() {
    let callback = installed_callback("pii", PRESIDIO_OFFLINE).await;
    let upstream = StreamWrapError::from(UpstreamError {
        message: "provider down".to_owned(),
    });
    let outputs = run_hook(&callback, vec![Err(upstream)], &mut Object::new()).await;
    assert_eq!(outputs.len(), 1);
    let Some(Err(StreamHookError::Loop(StreamLoopError::Source { source }))) = outputs.first()
    else {
        panic!("the upstream failure did not reach the client: {outputs:?}");
    };
    assert_eq!(source.to_string(), "provider down");
}

#[tokio::test]
async fn bridge_class_without_an_iterator_passes_through() {
    let callback = live_callback(
        Arc::new(LiveGuardrail::Compression),
        named_base("plain", false),
    );
    let outputs = run_hook(&callback, vec![Ok(text("kept"))], &mut Object::new()).await;
    assert_eq!(items_of(&outputs), texts(&["kept"]));
}

#[tokio::test]
async fn bridge_apply_guardrail_forwards_to_the_vendor() {
    let (callback, _seen) = shouting(None);
    let mut data = Object::new();
    let inputs = GuardrailApiInputs {
        texts: Some(vec!["original".to_owned()]),
        images: None,
        tools: None,
        tool_calls: None,
        structured_messages: None,
        model: None,
        stream_holdback_chars: None,
    };
    let applied = callback
        .apply_guardrail(inputs, &mut data, GuardrailInputType::Response)
        .await
        .unwrap();
    assert_eq!(applied.texts, Some(vec!["REWRITTEN".to_owned()]));
    assert_eq!(data.get("applied"), Some(&GuardrailValue::Boolean(true)));
}

#[rstest]
#[case::masked(true)]
#[case::plain(false)]
fn bridge_mask_response_content_reads_the_setting(#[case] masked: bool) {
    let callback = live_callback(
        Arc::new(LiveGuardrail::Compression),
        named_base("mask", masked),
    );
    assert_eq!(callback.mask_response_content(), masked);
}

#[tokio::test]
async fn bridge_output_handed_off_by_the_vendor_stays_open_after_its_run() {
    let writer = Arc::new(Mutex::new(None));
    let hook = Scripted(Script::HandOff(Arc::clone(&writer)));
    let live = Arc::new(LiveGuardrail::Vendor(Box::new(hook)));
    let callback = live_callback(live, named_base("handing-off", false));
    let key = caller();
    let mut data = Object::new();
    let call = IteratorCall {
        user_api_key_dict: &key,
        request_data: &mut data,
        kind: IteratorKind::Override,
        buffer_until_moderated_default: false,
    };
    let mut outputs = callback.iterator_hook(source(Vec::new()), call);
    assert!(outputs.next().now_or_never().is_none());
    let late_writer = writer
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
        .unwrap();
    late_writer.try_send(text("late")).unwrap();
    drop(late_writer);
    let rest: Outputs = outputs.collect().await;
    assert_eq!(items_of(&rest), texts(&["late"]));
}

#[tokio::test]
async fn bridge_vendor_pending_after_closing_its_output_still_ends_with_its_failure() {
    let live = Arc::new(LiveGuardrail::Vendor(Box::new(Scripted(Script::LateBlock))));
    let callback = live_callback(live, named_base("late", false));
    let outputs = run_hook(&callback, vec![Ok(text("a"))], &mut Object::new()).await;
    assert_eq!(outputs.len(), 1);
    let Some(Err(StreamHookError::Loop(StreamLoopError::Guardrail { source }))) = outputs.first()
    else {
        panic!("the vendor's late failure did not end the stream: {outputs:?}");
    };
    assert_eq!(source, &GuardrailFailure::Other("blocked late".to_owned()));
}
