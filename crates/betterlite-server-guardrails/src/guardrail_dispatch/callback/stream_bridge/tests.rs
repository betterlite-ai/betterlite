#![cfg(test)]

use std::future::ready;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::traits::UserApiKey;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_base::settings::GuardrailSettings;
use betterlite_guardrails::guardrail_deployment::markers::PreCallToken;
use betterlite_guardrails::guardrail_message_scope::{Object, StreamItem};
use betterlite_guardrails::guardrail_registry::callback::CallbackScoping;
use futures_util::{FutureExt as _, StreamExt as _, stream};
use rstest::rstest;
use tokio::sync::mpsc::Sender;
use tokio::task::yield_now;

use crate::guardrail_dispatch::callback::LiveCallback;
use crate::guardrail_dispatch::classes::GuardrailClasses;
use crate::guardrail_dispatch::live::LiveGuardrail;
use crate::guardrail_dispatch::stream::VendorStream;
use crate::guardrail_dispatch::tests::test_ports::ports;
use crate::guardrail_dispatch::tests::{PERMISSION, install, runtime};
use crate::guardrail_dispatch::vendor_hook::{HookFuture, VendorHook};
use crate::guardrails::callback_caps::caps::IteratorKind;
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback as _, HeaderHooks, HookOverrides, PostCallHooks, ProxyCallback as _,
    RequestHooks, StreamingHooks,
};
use crate::guardrails::proxy_stream_wrapper::env::{ItemStream, IteratorCall};
use crate::guardrails::proxy_stream_wrapper::error::{StreamWrapError, UpstreamError};
use crate::guardrails::unified_stream::StreamOutput;
use crate::guardrails::unified_stream::error::StreamLoopError;
use crate::guardrails::unified_stream_hook::error::StreamHookError;

const PRESIDIO: &str = r#"{"guardrail":"presidio","mode":"pre_call"}"#;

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
    }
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
    values.iter().map(|value| text(value)).collect()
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

#[rstest]
#[case::tool_permission("tools", PERMISSION)]
#[case::presidio("pii", PRESIDIO)]
#[tokio::test]
async fn bridge_unbridged_guardrail_fails_the_stream_closed(
    #[case] id: &str,
    #[case] params: &str,
) {
    let (held, store) = runtime(ports());
    install(&held, id, params).await;
    let live = GuardrailClasses::new(held, store).live(id).await.unwrap();
    let callback = live_callback(live, named_base(&format!("guard-{id}"), false));
    let outputs = run_hook(&callback, vec![Ok(text("secret"))], &mut Object::new()).await;
    assert_eq!(outputs.len(), 1);
    let Some(Err(StreamHookError::Loop(StreamLoopError::Guardrail {
        source: GuardrailFailure::Other(message),
    }))) = outputs.first()
    else {
        panic!("the stream was not failed closed: {outputs:?}");
    };
    assert!(message.contains(&format!("guard-{id}")), "{message}");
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
