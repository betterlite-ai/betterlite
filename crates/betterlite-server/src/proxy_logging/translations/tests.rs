#![cfg(test)]

use std::collections::BTreeMap;
use std::future::ready;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::types::Config;
use betterlite_core::guardrails::streaming_rewrite::shapes::{RequestData, StreamItem};
use betterlite_core::guardrails::streaming_rewrite::traits::UserApiKey;
use betterlite_core::routes::CallType;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_base::settings::GuardrailSettings;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::unified_dispatch::flags::{
    STREAMING_END_OF_STREAM_ONLY, STREAMING_SAMPLING_RATE, STREAMING_TRANSFORM_MODE,
};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_streaming::collected_assembly::silent::silent_hooks;
use futures_util::FutureExt as _;
use futures_util::StreamExt as _;
use futures_util::future::BoxFuture;
use futures_util::stream;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use tokio::sync::mpsc::{Receiver, Sender, channel};
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use super::assembler::CollectedAssembler;
use super::error::TranslationsError;
use super::post_call::{RegistryPostCall, RegistryPostCallError};
use super::registry::{install_translations, translation_registry, translations};
use super::stamps::ClockStamps;
use super::stream::{RegistryTranslations, stream_translations};
use crate::guardrails::bedrock_passthrough::event_stream::hook::PostCallSuccessHook as _;
use crate::guardrails::callback_caps::caps::IteratorKind;
use crate::guardrails::callback_caps::errors::GuardrailGateError;
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, GuardrailEvent, HookOverrides, ProxyCallback,
};
use crate::guardrails::chat_guardrail_translation::rewrites::rebuild_ended_stream::ChunkAssembler as _;
use crate::guardrails::chat_guardrail_translation::rewrites::response::MessageContent;
use crate::guardrails::hook_execution::execute::GuardrailBases;
use crate::guardrails::post_call_hooks::chunk::{StreamTranslation, StreamTranslationSource as _};
use crate::guardrails::proxy_stream_wrapper::env::{ItemStream, IteratorCall};
use crate::guardrails::proxy_stream_wrapper::error::StreamWrapError;
use crate::guardrails::unified_chat::stamps::StampSource as _;
use crate::guardrails::unified_guardrail::translation::UnifiedTranslation;
use crate::guardrails::unified_stream::StreamOutput;
use crate::guardrails::unified_stream::error::StreamLoopError;
use crate::guardrails::unified_stream_hook::error::StreamHookError;
use crate::proxy_logging::stream_guardrails::{CallbackContract, StreamTranslations as _};
use crate::proxy_logging::testing::{TestProxyLogging, proxy_logging};
use crate::server::application;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared_from_process;
use crate::state::{ServerState, logging_wiring};

type HookOutput = Result<StreamOutput, StreamHookError<StreamWrapError>>;

fn config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("")
    .unwrap()
}

// application() as run calls it, with the tracker the test drains afterwards
async fn started() -> (Arc<ServerState>, TaskTracker) {
    let config = config();
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let shared = shared_from_process(&config, &chat, Arc::new(PythonHooks::new(None))).unwrap();
    let tasks = TaskTracker::new();
    let (_router, state) = application(&config, chat, shared, &tasks).await.unwrap();
    (state, tasks)
}

async fn stop(state: &Arc<ServerState>, tasks: &TaskTracker) {
    logging_wiring::Slot::wiring(state)
        .unwrap()
        .pipeline
        .stop()
        .await;
    tasks.close();
    tasks.wait().await;
}

// a ServerState as application() builds it, before any startup step runs
fn bare_state() -> Arc<ServerState> {
    let config = config();
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let shared = shared_from_process(&config, &chat, Arc::new(PythonHooks::new(None))).unwrap();
    Arc::new(ServerState::new(&config, Arc::new(chat), shared))
}

// the state stays with the translations, so the registry's Weak<ProxyLogging> still upgrades
fn installed_translations(
    bases: Option<Arc<GuardrailBase>>,
) -> (Arc<ServerState>, RegistryTranslations) {
    let state = bare_state();
    let registry = translation_registry(&state).unwrap();
    install_translations(&state.shared.proxy_logging, registry).unwrap();
    let translations = stream_translations(&state, Arc::new(FixedBases(bases))).unwrap();
    (state, translations)
}

fn fixed_now() -> SystemTime {
    UNIX_EPOCH.checked_add(Duration::from_secs(1_234)).unwrap()
}

fn fixed_id() -> Uuid {
    Uuid::from_u128(7_u128)
}

fn before_epoch() -> SystemTime {
    UNIX_EPOCH.checked_sub(Duration::from_secs(1)).unwrap()
}

fn text(value: &str) -> GuardrailValue {
    GuardrailValue::Text(value.to_owned())
}

fn chunk(content: &str, finish_reason: Option<&str>) -> Object {
    let reason = finish_reason.map_or(GuardrailValue::Null, text);
    let delta = Object::from([
        ("role".to_owned(), text("assistant")),
        ("content".to_owned(), text(content)),
    ]);
    let choice = Object::from([
        ("index".to_owned(), GuardrailValue::SignedInteger(0_i64)),
        ("delta".to_owned(), GuardrailValue::Object(delta)),
        ("finish_reason".to_owned(), reason),
    ]);
    Object::from([
        ("id".to_owned(), text("chatcmpl-stream")),
        ("object".to_owned(), text("chat.completion.chunk")),
        (
            "created".to_owned(),
            GuardrailValue::SignedInteger(1_700_000_000_i64),
        ),
        ("model".to_owned(), text("gpt-4o")),
        (
            "choices".to_owned(),
            GuardrailValue::Array(vec![GuardrailValue::Object(choice)]),
        ),
    ])
}

fn chat_items() -> Vec<StreamItem> {
    vec![
        StreamItem::Json(GuardrailValue::Object(chunk("hello ", None))),
        StreamItem::Json(GuardrailValue::Object(chunk("world", Some("stop")))),
    ]
}

// open chat chunks with no object marker, so only the request route can resolve their translation
fn unmarked_items() -> Vec<StreamItem> {
    let mut items = Vec::new();
    for content in ["hello ", "world"] {
        let mut fields = chunk(content, None);
        fields.remove("object");
        items.push(StreamItem::Json(GuardrailValue::Object(fields)));
    }
    items
}

fn user_key() -> UserApiKey {
    UserApiKey::from([("user_id".to_owned(), text("user-1"))])
}

fn key_on(route: Option<&str>) -> UserAPIKeyAuth {
    let mut fields = BTreeMap::new();
    if let Some(given) = route {
        fields.insert(
            "request_route".to_owned(),
            JsonData::String(given.to_owned()),
        );
    }
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

fn scan_base() -> Arc<GuardrailBase> {
    let mut base = GuardrailBase {
        settings: GuardrailSettings::default(),
        mode: None,
    };
    base.settings.guardrail_name = Some("scan".to_owned());
    Arc::new(base)
}

// The CustomGuardrail settings every callback resolves to, or none
struct FixedBases(Option<Arc<GuardrailBase>>);

impl GuardrailBases for FixedBases {
    fn base(&self, _callback: &dyn ProxyCallback) -> Option<Arc<GuardrailBase>> {
        self.0.as_ref().map(Arc::clone)
    }
}

// A guardrail whose apply_guardrail counts its scans and answers the inputs unchanged, or blocks when told to
#[derive(Default)]
struct CountingGuard {
    scans: Mutex<usize>,
    blocks: bool,
    attributes: BTreeMap<String, GuardrailValue>,
    rewrite: Option<&'static str>,
}

impl CountingGuard {
    fn scans(&self) -> usize {
        *self.scans.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl GuardrailCallback for CountingGuard {
    fn guardrail_name(&self) -> Option<&str> {
        None
    }

    fn run_in_parallel(&self) -> bool {
        false
    }

    fn scan_raw_request(&self) -> bool {
        false
    }

    fn use_native_during_call_hook(&self) -> bool {
        false
    }

    fn event_hook_is_set(&self) -> bool {
        true
    }

    fn moderation_check(&self) -> Option<&str> {
        None
    }

    fn should_run_guardrail(
        &self,
        _data: &JsonMap,
        _event: GuardrailEvent,
    ) -> Result<bool, GuardrailGateError> {
        Ok(true)
    }

    fn mark_pre_call_hook_ran(&self, _data: &mut JsonMap) {}

    fn streaming_attributes(&self) -> BTreeMap<String, GuardrailValue> {
        self.attributes.clone()
    }
}

impl ProxyCallback for CountingGuard {
    fn overrides(&self) -> HookOverrides {
        HookOverrides::default()
    }

    fn class_name(&self) -> &'static str {
        "counting_guard"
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
        Some(self)
    }

    fn apply_guardrail<'call>(
        &'call self,
        mut inputs: GuardrailApiInputs,
        _data: &'call mut Object,
        _input_type: GuardrailInputType,
    ) -> BoxFuture<'call, Result<GuardrailApiInputs, GuardrailFailure>> {
        let mut scans = self.scans.lock().unwrap_or_else(PoisonError::into_inner);
        *scans = scans.saturating_add(1);
        drop(scans);
        if self.blocks {
            return Box::pin(ready(Err(GuardrailFailure::Other("blocked".to_owned()))));
        }
        if let Some(suffix) = self.rewrite {
            for text in inputs.texts.iter_mut().flatten() {
                text.push_str(suffix);
            }
        }
        Box::pin(ready(Ok(inputs)))
    }
}

// What one streamed call hands the iterator hook
struct Feed<'feed> {
    items: Vec<StreamItem>,
    route: Option<&'feed str>,
    key: UserApiKey,
    buffered: bool,
}

fn chat_feed(items: Vec<StreamItem>) -> Feed<'static> {
    Feed {
        items,
        route: Some("/v1/chat/completions"),
        key: user_key(),
        buffered: false,
    }
}

async fn hooked(
    translations: &RegistryTranslations,
    guard: &Arc<CountingGuard>,
    feed: Feed<'_>,
) -> Vec<HookOutput> {
    let mut data = RequestData::new();
    let source: ItemStream<'_> = Box::pin(stream::iter(feed.items.into_iter().map(Ok)));
    let call = IteratorCall {
        user_api_key_dict: &feed.key,
        request_data: &mut data,
        kind: IteratorKind::ApplyGuardrail,
        buffer_until_moderated_default: feed.buffered,
    };
    let callback = Arc::clone(guard);
    translations
        .iterator_hook(CallbackContract(callback), source, call, feed.route)
        .collect()
        .await
}

fn stop_reason(outputs: &[HookOutput]) -> &str {
    match outputs {
        [
            Err(StreamHookError::Loop(StreamLoopError::Guardrail {
                source: GuardrailFailure::Other(reason),
            })),
        ] => reason,
        [..] => panic!("the stream did not stop with one guardrail error"),
    }
}

fn passed_items(outputs: &[HookOutput]) -> Vec<StreamItem> {
    outputs
        .iter()
        .map(|output| match output {
            Ok(StreamOutput::Item(item)) => item.clone(),
            Ok(StreamOutput::BlockChunks(_)) => panic!("the stream was blocked"),
            Err(error) => panic!("the stream failed: {error}"),
        })
        .collect()
}

fn queued_channel(chunks: &[StreamItem]) -> (Sender<StreamItem>, Receiver<StreamItem>) {
    let (sender, receiver) = channel::<StreamItem>(chunks.len().max(1_usize));
    for item in chunks {
        sender.try_send(item.clone()).unwrap();
    }
    (sender, receiver)
}

// an open channel stream that stays pending until its sender is dropped
fn open_channel(chunks: &[StreamItem]) -> (Sender<StreamItem>, ItemStream<'static>) {
    let (sender, receiver) = queued_channel(chunks);
    let source: ItemStream<'static> =
        Box::pin(stream::unfold(receiver, |mut incoming| async move {
            incoming
                .recv()
                .await
                .map(|item| (Ok::<StreamItem, StreamWrapError>(item), incoming))
        }));
    (sender, source)
}

fn chunk_items(contents: &[&str], finish_at: usize) -> Vec<StreamItem> {
    contents
        .iter()
        .enumerate()
        .map(|(index, content)| {
            let finish = (index == finish_at).then_some("stop");
            StreamItem::Json(GuardrailValue::Object(chunk(content, finish)))
        })
        .collect()
}

fn delta_content(item: &StreamItem) -> Option<String> {
    let StreamItem::Json(GuardrailValue::Object(fields)) = item else {
        return None;
    };
    let Some(GuardrailValue::Array(choices)) = fields.get("choices") else {
        return None;
    };
    let Some(GuardrailValue::Object(choice)) = choices.first() else {
        return None;
    };
    let Some(GuardrailValue::Object(delta)) = choice.get("delta") else {
        return None;
    };
    let Some(GuardrailValue::Text(content)) = delta.get("content") else {
        return None;
    };
    Some(content.clone())
}

#[tokio::test]
async fn translations_application_installs_one_registry_with_a_chat_completions_entry() {
    let (state, tasks) = started().await;
    let logging = &state.shared.proxy_logging;
    let holders = Arc::strong_count(logging);
    let registry = translations(logging).unwrap();
    let chat = registry.get(CallType::Acompletion).unwrap();
    assert!(chat.chat_completions);
    assert!(matches!(chat.translation, UnifiedTranslation::Chat(_)));
    assert!(Arc::ptr_eq(&registry, &translations(logging).unwrap()));
    let extra = translation_registry(&state).unwrap();
    assert_eq!(Arc::strong_count(logging), holders);
    drop(extra);
    stop(&state, &tasks).await;
}

#[tokio::test]
async fn translations_a_second_install_fails_and_keeps_the_first() {
    let fresh = proxy_logging().unwrap();
    assert!(translations(&fresh.logging).is_none());
    let (state, tasks) = started().await;
    let logging = &state.shared.proxy_logging;
    let first = translations(logging).unwrap();
    let again = install_translations(logging, translation_registry(&state).unwrap());
    assert!(matches!(again, Err(TranslationsError::AlreadyInstalled)));
    assert!(Arc::ptr_eq(&first, &translations(logging).unwrap()));
    stop(&state, &tasks).await;
}

#[tokio::test]
async fn translations_stream_translations_need_the_installed_registry() {
    let state = bare_state();
    let missing = stream_translations(&state, Arc::new(FixedBases(None)));
    assert!(matches!(missing, Err(TranslationsError::Missing)));
}

#[rstest]
#[case::chat_completions(Some("/v1/chat/completions"), StreamTranslation::Present { assembles: true })]
#[case::embeddings(Some("/v1/embeddings"), StreamTranslation::Present { assembles: false })]
#[case::route_without_translation(Some("/v1/files/file-abc"), StreamTranslation::Absent)]
#[case::unknown_route(Some("/not/a/route"), StreamTranslation::Absent)]
#[case::empty_route(Some(""), StreamTranslation::Absent)]
#[case::no_route(None, StreamTranslation::Absent)]
#[tokio::test]
async fn translations_stream_translation_follows_the_request_route(
    #[case] route: Option<&str>,
    #[case] expected: StreamTranslation,
) {
    let (_state, translations) = installed_translations(None);
    assert_eq!(translations.route_translation(route), expected);
    assert_eq!(translations.translation(&key_on(route)), expected);
}

#[tokio::test]
async fn translations_post_call_runs_the_live_logging_and_errors_once_it_is_dropped() {
    let TestProxyLogging {
        logging,
        hooks,
        statuses: _statuses,
    } = proxy_logging().unwrap();
    let hook = RegistryPostCall(Arc::downgrade(&logging));
    let answer = hook
        .post_call_success_hook(&BTreeMap::new(), &user_key(), text("hello"))
        .await
        .unwrap();
    assert_eq!(answer, text("hello"));
    assert_eq!(hooks.calls().successes, 1_usize);
    drop(logging);
    let dropped = hook
        .post_call_success_hook(&BTreeMap::new(), &user_key(), text("hello"))
        .await;
    assert!(matches!(dropped, Err(RegistryPostCallError::Dropped)));
    assert_eq!(hooks.calls().successes, 1_usize);
}

#[test]
fn translations_two_stamps_differ() {
    let stamps = ClockStamps {
        now: fixed_now,
        next_id: Uuid::new_v4,
    };
    let first = stamps.stamp();
    let second = stamps.stamp();
    assert_ne!(first.response_id, second.response_id);
    assert_ne!(first.message_id, second.message_id);
    let response_uuid = first.response_id.strip_prefix("resp_").unwrap();
    let message_uuid = first.message_id.strip_prefix("msg_").unwrap();
    assert_ne!(response_uuid, message_uuid);
    assert_eq!(
        Uuid::parse_str(response_uuid).unwrap().get_version_num(),
        4_usize
    );
    assert_eq!(
        Uuid::parse_str(message_uuid).unwrap().get_version_num(),
        4_usize
    );
    assert_eq!(first.created_at, 1_234_i64);
}

#[test]
fn translations_stamps_before_the_epoch_read_zero() {
    let stamps = ClockStamps {
        now: before_epoch,
        next_id: fixed_id,
    };
    assert_eq!(stamps.stamp().created_at, 0_i64);
}

#[test]
fn translations_stamps_draw_both_ids_from_the_given_generator() {
    let stamps = ClockStamps {
        now: fixed_now,
        next_id: fixed_id,
    };
    let stamp = stamps.stamp();
    assert_eq!(
        stamp.response_id,
        "resp_00000000-0000-0000-0000-000000000007"
    );
    assert_eq!(stamp.message_id, "msg_00000000-0000-0000-0000-000000000007");
}

#[tokio::test]
async fn translations_assembler_joins_the_streamed_text() {
    let assembler = CollectedAssembler {
        counter: Arc::new(CollectedCounter::bundled().unwrap()),
        hooks: Arc::new(silent_hooks().unwrap()),
        now: fixed_now,
    };
    let response = assembler
        .assemble(&[chunk("hello ", None), chunk("world", Some("stop"))])
        .await
        .unwrap();
    let choice = response.choices.first().unwrap();
    assert_eq!(
        choice.message.content,
        Some(MessageContent::Text("hello world".to_owned()))
    );
    assert_eq!(response.model.as_deref(), Some("gpt-4o"));
}

#[tokio::test]
async fn translations_iterator_hook_stops_without_guardrail_settings() {
    let (_state, translations) = installed_translations(None);
    let guard = Arc::new(CountingGuard::default());
    let outputs = hooked(&translations, &guard, chat_feed(chat_items())).await;
    assert_eq!(
        stop_reason(&outputs),
        "guardrail None has no guardrail settings to scan the streamed response with, so the stream stops"
    );
    assert_eq!(guard.scans(), 0_usize);
}

#[tokio::test]
async fn translations_iterator_hook_stops_on_an_unreadable_key() {
    let (_state, translations) = installed_translations(Some(scan_base()));
    let guard = Arc::new(CountingGuard::default());
    let key = UserApiKey::from([("api_key".to_owned(), GuardrailValue::SignedInteger(7_i64))]);
    let feed = Feed {
        key,
        ..chat_feed(chat_items())
    };
    let outputs = hooked(&translations, &guard, feed).await;
    let reason = stop_reason(&outputs);
    assert!(reason.starts_with("guardrail scan "), "{reason}");
    assert!(reason.ends_with(", so the stream stops"), "{reason}");
    assert_eq!(guard.scans(), 0_usize);
}

#[tokio::test]
async fn translations_iterator_hook_scans_a_chat_stream_through_the_registry() {
    let (_state, translations) = installed_translations(Some(scan_base()));
    let guard = Arc::new(CountingGuard::default());
    let outputs = hooked(&translations, &guard, chat_feed(unmarked_items())).await;
    assert_eq!(passed_items(&outputs), unmarked_items());
    assert!(guard.scans() >= 1_usize);
}

#[rstest]
#[case::buffered(true, 0_usize)]
#[case::streamed(false, 2_usize)]
#[tokio::test]
async fn translations_iterator_hook_forwards_the_buffer_default(
    #[case] buffered: bool,
    #[case] sent_before_block: usize,
) {
    let (_state, translations) = installed_translations(Some(scan_base()));
    let guard = Arc::new(CountingGuard {
        scans: Mutex::new(0_usize),
        blocks: true,
        attributes: BTreeMap::new(),
        rewrite: None,
    });
    let feed = Feed {
        buffered,
        ..chat_feed(unmarked_items())
    };
    let outputs = hooked(&translations, &guard, feed).await;
    let (last, sent) = outputs.split_last().unwrap();
    assert!(last.is_err(), "the end scan did not block");
    let mut expected = unmarked_items();
    expected.truncate(sent_before_block);
    assert_eq!(passed_items(sent), expected);
    assert!(guard.scans() >= 1_usize);
}

#[tokio::test]
async fn translations_iterator_hook_passes_a_stream_with_no_translation() {
    let (_state, translations) = installed_translations(Some(scan_base()));
    let guard = Arc::new(CountingGuard::default());
    let items = vec![StreamItem::Json(text("plain"))];
    let feed = Feed {
        route: None,
        ..chat_feed(items.clone())
    };
    let outputs = hooked(&translations, &guard, feed).await;
    assert_eq!(passed_items(&outputs), items);
    assert_eq!(guard.scans(), 0_usize);
}

#[tokio::test]
async fn translations_stream_attributes_sampling_rate_ends_stream_after_first_chunk() {
    let (_state, translations) = installed_translations(Some(scan_base()));
    let guard = Arc::new(CountingGuard {
        scans: Mutex::new(0_usize),
        blocks: true,
        attributes: BTreeMap::from([(
            STREAMING_SAMPLING_RATE.to_owned(),
            GuardrailValue::UnsignedInteger(2),
        )]),
        rewrite: None,
    });
    let chunks = chunk_items(&["a", "b", "c", "d", "e"], 4);
    let outputs = hooked(&translations, &guard, chat_feed(chunks.clone())).await;
    assert_eq!(outputs.len(), 2_usize);
    assert_eq!(passed_items(&outputs[..1]), chunks[..1].to_vec());
    assert_eq!(stop_reason(&outputs[1..]), "blocked");
    assert_eq!(guard.scans(), 1_usize);
}

#[tokio::test]
async fn translations_stream_attributes_default_sampling_rate_lets_four_chunks_through() {
    let (_state, translations) = installed_translations(Some(scan_base()));
    let guard = Arc::new(CountingGuard {
        scans: Mutex::new(0_usize),
        blocks: true,
        attributes: BTreeMap::new(),
        rewrite: None,
    });
    let chunks = chunk_items(&["a", "b", "c", "d", "e"], 4);
    let outputs = hooked(&translations, &guard, chat_feed(chunks.clone())).await;
    assert_eq!(outputs.len(), 5_usize);
    assert_eq!(passed_items(&outputs[..4]), chunks[..4].to_vec());
    assert_eq!(stop_reason(&outputs[4..]), "blocked");
    assert_eq!(guard.scans(), 1_usize);
}

#[tokio::test]
async fn translations_stream_attributes_end_of_stream_only_holds_finish_chunk() {
    let (_state, translations) = installed_translations(Some(scan_base()));
    let guard = Arc::new(CountingGuard {
        scans: Mutex::new(0_usize),
        blocks: false,
        attributes: BTreeMap::from([(
            STREAMING_END_OF_STREAM_ONLY.to_owned(),
            GuardrailValue::Boolean(true),
        )]),
        rewrite: None,
    });
    let chunks = chunk_items(&["a", "b", "c", "d", "e"], 2);
    let (sender, source) = open_channel(&chunks);
    let key = user_key();
    let mut data = RequestData::new();
    let call = IteratorCall {
        user_api_key_dict: &key,
        request_data: &mut data,
        kind: IteratorKind::ApplyGuardrail,
        buffer_until_moderated_default: false,
    };
    let callback = Arc::clone(&guard);
    let mut outputs = translations.iterator_hook(
        CallbackContract(callback),
        source,
        call,
        Some("/v1/chat/completions"),
    );
    let mut early = Vec::new();
    while let Some(output) = outputs.next().now_or_never().flatten() {
        early.push(output);
    }
    assert_eq!(passed_items(&early), chunks[..2].to_vec());
    assert_eq!(guard.scans(), 0_usize);
    drop(sender);
    let rest: Vec<HookOutput> = outputs.collect().await;
    assert_eq!(passed_items(&rest), chunks[2..].to_vec());
    assert_eq!(guard.scans(), 1_usize);
}

#[tokio::test]
async fn translations_stream_attributes_incremental_diff_sends_rewritten_delta() {
    let (_state, translations) = installed_translations(Some(scan_base()));
    let guard = Arc::new(CountingGuard {
        scans: Mutex::new(0_usize),
        blocks: false,
        attributes: BTreeMap::from([(
            STREAMING_TRANSFORM_MODE.to_owned(),
            text("incremental_diff"),
        )]),
        rewrite: Some("!"),
    });
    let chunks = chunk_items(&["a", "b", "c", "d", "e"], 4);
    let outputs = hooked(&translations, &guard, chat_feed(chunks)).await;
    let items = passed_items(&outputs);
    assert_eq!(items.len(), 1_usize);
    assert_eq!(delta_content(&items[0]).as_deref(), Some("abcde!"));
    assert_eq!(guard.scans(), 1_usize);
}
