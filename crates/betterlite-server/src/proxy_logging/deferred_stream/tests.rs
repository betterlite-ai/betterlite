#![cfg(test)]

pub(crate) mod server;
pub(crate) mod support;

use std::collections::BTreeMap;
use std::str::FromStr as _;
use std::sync::{Arc, Mutex};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::fields::usage::parse::usage_from_mapping;
use betterlite_logging::fields::usage::project::usage_json;
use betterlite_logging::logging_state::parked_stream::ParkedAssembled;
use betterlite_logging::passthrough_stream_lifecycle::ports::{
    DeferredStreamLogging as _, StreamJobKind,
};
use betterlite_logging::payload::response::served_texts;
use betterlite_models::decisions::Json;
use rstest::rstest;
use rust_decimal::Decimal;
use serde_json::Number;

use super::arming::StreamProducer;
use super::{DeferredGuardrailSource as _, DeferredRequestData as _, has_post_call_guardrails};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{GuardrailEvent, ProxyCallback};
use crate::guardrails::proxy_stream_wrapper::error::StreamWrapError;
use crate::guardrails::proxy_stream_wrapper::serve_log::{
    ParkedStreamLogging, discard_for_failure, fire,
};
use crate::pre_call::route_type::RouteType;
use crate::proxy_logging::state::ProxyLogging;
use crate::proxy_logging::state::callbacks::add_guardrail_callbacks;
use crate::proxy_logging::stream_guardrails::install_stream_parts;
use crate::proxy_logging::testing::proxy_logging;
use support::{
    FakeBases, FakeGuard, Gate, Harness, Hooked, Listed, RecordedQueue, assembled_response,
    flagged_job, hook_execution, installed_parts, lock, object, text,
};

fn replaced() -> JsonValue {
    JsonValue::String("redacted by the guardrail".to_owned())
}

fn callback(hooked: &Arc<Hooked>) -> Arc<dyn ProxyCallback> {
    Arc::<Hooked>::clone(hooked)
}

fn parked(harness: &Harness) -> &dyn ParkedStreamLogging {
    &harness.parking
}

fn blocked() -> ProxyHookError {
    ProxyHookError::Http {
        status: 400,
        detail: "the guardrail blocked the response".to_owned(),
    }
}

#[rstest]
#[case::unset_event_hook("guard", true, None, false)]
#[case::pre_call_only("guard", true, Some(LitellmParamsMode::One("pre_call".to_owned())), false)]
#[case::post_call("guard", true, Some(LitellmParamsMode::One("post_call".to_owned())), true)]
#[case::list_with_post_call(
    "guard",
    true,
    Some(LitellmParamsMode::Many(vec!["pre_call".to_owned(), "post_call".to_owned()])),
    true
)]
#[case::not_a_guardrail("guard", false, Some(LitellmParamsMode::One("post_call".to_owned())), false)]
#[case::no_settings("other", true, Some(LitellmParamsMode::One("post_call".to_owned())), false)]
fn deferred_post_call_guardrails_need_a_post_call_event_hook(
    #[case] settings_for: &'static str,
    #[case] is_guardrail: bool,
    #[case] event_hook: Option<LitellmParamsMode>,
    #[case] expected: bool,
) {
    let mut hooked = Hooked::named("guard", Ok(None));
    if !is_guardrail {
        hooked.guardrail = None;
    }
    let bases = FakeBases(BTreeMap::from([(settings_for, event_hook)]));
    let listed: Vec<Arc<dyn ProxyCallback>> = vec![Arc::new(hooked)];
    assert_eq!(has_post_call_guardrails(&listed, &bases), expected);
}

#[rstest]
#[case::chat_wrapper(StreamProducer::ChatWrapper, RouteType::Completion, true)]
#[case::chat_wrapper_on_any_route(StreamProducer::ChatWrapper, RouteType::AnthropicMessages, true)]
#[case::native_messages(
    StreamProducer::Native(Arc::new(RecordedQueue::default())),
    RouteType::AnthropicMessages,
    true
)]
#[case::native_responses(
    StreamProducer::Native(Arc::new(RecordedQueue::default())),
    RouteType::Responses,
    true
)]
#[case::native_chat_route(
    StreamProducer::Native(Arc::new(RecordedQueue::default())),
    RouteType::Completion,
    false
)]
#[case::raw_passthrough(StreamProducer::Raw, RouteType::LlmPassthroughRoute, false)]
#[case::raw_messages(StreamProducer::Raw, RouteType::AnthropicMessages, false)]
fn deferred_arming_follows_the_stream_producer(
    #[case] producer: StreamProducer,
    #[case] route_type: RouteType,
    #[case] armed: bool,
) {
    let harness = Harness::with_cost(None);
    harness.arm(producer, route_type, harness.source(Vec::new(), &[]));
    assert_eq!(harness.armed(), armed);
    assert_eq!(harness.park(assembled_response(), Some(false)), armed);
}

#[tokio::test]
async fn deferred_chat_completion_runs_a_native_hook_before_success() {
    let harness = Harness::with_cost(None);
    let mut native = Hooked::named("native", Ok(Some(replaced())));
    native.hooks.apply_guardrail = true;
    native.native = true;
    let hooked = Arc::new(native);
    harness.arm(
        StreamProducer::ChatWrapper,
        RouteType::Completion,
        harness.source(vec![callback(&hooked)], &[]),
    );
    assert!(harness.park(assembled_response(), Some(true)));
    fire(Some(parked(&harness)));
    harness.drain().await;
    let seen = lock(&hooked.seen).clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(
        seen[0].1,
        JsonValue::from_str("{\"object\":\"chat.completion\",\"id\":\"chatcmpl-parked\"}").unwrap()
    );
    let dispatched = harness.dispatched();
    assert_eq!(dispatched.len(), 1);
    assert_eq!(dispatched[0].response, text("redacted by the guardrail"));
    assert_eq!(dispatched[0].cache_hit, Some(true));
    assert!(dispatched[0].prefer_async_handlers);
    assert!(!dispatched[0].timed);
}

#[tokio::test]
async fn deferred_native_completion_logs_the_assembled_response_without_guardrails() {
    let harness = Harness::with_cost(None);
    let hooked = Arc::new(Hooked::named("guard", Ok(Some(replaced()))));
    harness.arm(
        StreamProducer::Native(Arc::<RecordedQueue>::clone(&harness.queue)),
        RouteType::AnthropicMessages,
        harness.source(vec![callback(&hooked)], &[]),
    );
    assert!(harness.park(assembled_response(), None));
    fire(Some(parked(&harness)));
    harness.drain().await;
    assert_eq!(hooked.calls(), 0);
    let dispatched = harness.dispatched();
    assert_eq!(dispatched.len(), 1);
    assert_eq!(dispatched[0].response, assembled_response());
    assert_eq!(dispatched[0].cache_hit, None);
    assert!(dispatched[0].prefer_async_handlers);
    assert!(!dispatched[0].timed);
}

#[tokio::test]
async fn deferred_native_completion_enqueues_a_parked_job() {
    let harness = Harness::with_cost(None);
    harness.arm(
        StreamProducer::Native(Arc::<RecordedQueue>::clone(&harness.queue)),
        RouteType::Responses,
        harness.source(Vec::new(), &[]),
    );
    let ran = Arc::new(Mutex::new(false));
    harness.parking.park(flagged_job(&ran));
    fire(Some(parked(&harness)));
    harness.drain().await;
    let kinds: Vec<StreamJobKind> = lock(&harness.queue.jobs)
        .iter()
        .map(|job| job.kind)
        .collect();
    assert_eq!(kinds, vec![StreamJobKind::Success]);
    assert!(!*lock(&ran));
    let enqueued = lock(&harness.queue.jobs).pop().expect("the enqueued job");
    enqueued.work.await;
    assert!(*lock(&ran));
    assert!(harness.dispatched().is_empty());
}

#[tokio::test]
async fn deferred_chat_completion_runs_a_parked_job() {
    let harness = Harness::with_cost(None);
    harness.arm(
        StreamProducer::ChatWrapper,
        RouteType::Completion,
        harness.source(Vec::new(), &[]),
    );
    let ran = Arc::new(Mutex::new(false));
    harness.parking.park(flagged_job(&ran));
    fire(Some(parked(&harness)));
    harness.drain().await;
    assert!(*lock(&ran));
    assert!(harness.dispatched().is_empty());
}

#[test]
fn deferred_take_without_parked_args_keeps_the_completion() {
    let harness = Harness::with_cost(None);
    harness.arm(
        StreamProducer::ChatWrapper,
        RouteType::Completion,
        harness.source(Vec::new(), &[]),
    );
    assert!(harness.parking.take_deferred().is_none());
    assert!(harness.armed());
}

#[test]
fn deferred_take_without_a_completion_keeps_the_assembled_args() {
    let harness = Harness::with_cost(None);
    lock(&harness.parking.state).parked.assembled = Some(ParkedAssembled {
        response: assembled_response(),
        cache_hit: None,
    });
    assert!(harness.parking.take_deferred().is_none());
    assert!(harness.parking.parked_assembled().is_some());
}

#[test]
fn deferred_take_without_a_completion_keeps_the_parked_job() {
    let harness = Harness::with_cost(None);
    let ran = Arc::new(Mutex::new(false));
    harness.parking.park(flagged_job(&ran));
    assert!(harness.parking.take_deferred().is_none());
    assert!(lock(&harness.parking.parked_job).is_some());
}

#[tokio::test]
async fn deferred_fire_schedules_once() {
    let harness = Harness::with_cost(None);
    harness.arm(
        StreamProducer::ChatWrapper,
        RouteType::Completion,
        harness.source(Vec::new(), &[]),
    );
    assert!(harness.park(assembled_response(), Some(false)));
    fire(Some(parked(&harness)));
    fire(Some(parked(&harness)));
    harness.drain().await;
    assert_eq!(harness.dispatched().len(), 1);
    assert!(!harness.armed());
    assert!(harness.parking.parked_assembled().is_none());
}

#[tokio::test]
async fn deferred_request_data_edited_after_arming_reaches_the_guardrail_run() {
    let harness = Harness::with_cost(None);
    let hooked = Arc::new(Hooked::named("guard", Ok(None)));
    harness.arm(
        StreamProducer::ChatWrapper,
        RouteType::Completion,
        harness.source(vec![callback(&hooked)], &[]),
    );
    lock(&harness.data.0).insert("late".to_owned(), GuardrailValue::Text("edit".to_owned()));
    assert!(harness.park(assembled_response(), None));
    fire(Some(parked(&harness)));
    harness.drain().await;
    let seen = lock(&hooked.seen).clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(
        seen[0].0.get("late"),
        Some(&JsonValue::String("edit".to_owned()))
    );
    assert_eq!(seen[0].0.get("merged"), Some(&JsonValue::Bool(true)));
    let asked = hooked.asked();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].0, GuardrailEvent::PostCall);
    assert_eq!(asked[0].1.get("merged"), Some(&JsonValue::Bool(true)));
    assert_eq!(
        asked[0].1.get("late"),
        Some(&JsonValue::String("edit".to_owned()))
    );
    let streamed_from = lock(&harness.streamed_from).clone();
    assert_eq!(streamed_from.len(), 1);
    assert_eq!(
        streamed_from[0].get("late"),
        Some(&GuardrailValue::Text("edit".to_owned()))
    );
    assert!(!streamed_from[0].contains_key("merged"));
    assert_eq!(harness.data.current(), lock(&harness.data.0).clone());
}

fn not_a_guardrail() -> Hooked {
    let mut hooked = Hooked::named("logger", Ok(Some(replaced())));
    hooked.guardrail = None;
    hooked
}

fn not_selected() -> Hooked {
    let mut hooked = Hooked::named("unselected", Ok(Some(replaced())));
    hooked.guardrail = Some(FakeGuard::new("unselected", Gate::Run(false)));
    hooked
}

fn unified() -> Hooked {
    let mut hooked = Hooked::named("unified", Ok(Some(replaced())));
    hooked.hooks.apply_guardrail = true;
    hooked
}

fn iterator_override() -> Hooked {
    let mut hooked = Hooked::named("iterating", Ok(Some(replaced())));
    hooked.hooks.streaming.iterator = true;
    hooked
}

#[rstest]
#[case::not_a_guardrail(not_a_guardrail(), &[])]
#[case::stream_gated(Hooked::named("gated", Ok(Some(replaced()))), &["gated"])]
#[case::not_selected(not_selected(), &[])]
#[case::unified_apply_guardrail(unified(), &[])]
#[case::iterator_override(iterator_override(), &[])]
#[tokio::test]
async fn deferred_guardrail_walk_skips(#[case] skipped: Hooked, #[case] gated: &[&str]) {
    let harness = Harness::with_cost(None);
    let hooked = Arc::new(skipped);
    harness.arm(
        StreamProducer::ChatWrapper,
        RouteType::Completion,
        harness.source(vec![callback(&hooked)], gated),
    );
    assert!(harness.park(assembled_response(), None));
    fire(Some(parked(&harness)));
    harness.drain().await;
    assert_eq!(hooked.calls(), 0);
    assert!(
        hooked
            .asked()
            .iter()
            .all(|(event, _data)| *event == GuardrailEvent::PostCall)
    );
    let dispatched = harness.dispatched();
    assert_eq!(dispatched.len(), 1);
    assert_eq!(dispatched[0].response, assembled_response());
}

#[rstest]
#[case::without_metadata(None, object(&[("guardrail_blocked", Json::Bool(true))]))]
#[case::with_metadata(
    Some(object(&[("user", text("alice"))])),
    object(&[("user", text("alice")), ("guardrail_blocked", Json::Bool(true))])
)]
#[tokio::test]
async fn deferred_http_block_marks_guardrail_blocked_and_still_logs(
    #[case] metadata: Option<Json>,
    #[case] expected: Json,
) {
    let harness = Harness::with_cost(None);
    if let Some(existing) = metadata {
        lock(&harness.parking.state)
            .model_call_details
            .insert("metadata".to_owned(), existing);
    }
    let hooked = Arc::new(Hooked::named("blocker", Err(blocked())));
    harness.arm(
        StreamProducer::ChatWrapper,
        RouteType::Completion,
        harness.source(vec![callback(&hooked)], &[]),
    );
    assert!(harness.park(assembled_response(), None));
    fire(Some(parked(&harness)));
    harness.drain().await;
    assert_eq!(hooked.calls(), 1);
    assert_eq!(harness.call_detail("metadata"), Some(expected));
    let dispatched = harness.dispatched();
    assert_eq!(dispatched.len(), 1);
    assert_eq!(dispatched[0].response, assembled_response());
}

#[tokio::test]
async fn deferred_other_hook_error_is_not_a_block_and_the_walk_goes_on() {
    let harness = Harness::with_cost(None);
    let failing = Arc::new(Hooked::named(
        "failing",
        Err(ProxyHookError::Other(
            "the guardrail API timed out".to_owned(),
        )),
    ));
    let replacing = Arc::new(Hooked::named("replacing", Ok(Some(replaced()))));
    let listed = vec![callback(&failing), callback(&replacing)];
    harness.arm(
        StreamProducer::ChatWrapper,
        RouteType::Completion,
        harness.source(listed, &[]),
    );
    assert!(harness.park(assembled_response(), None));
    fire(Some(parked(&harness)));
    harness.drain().await;
    assert_eq!(harness.call_detail("metadata"), None);
    assert_eq!(replacing.calls(), 1);
    assert_eq!(
        lock(&replacing.seen)[0].0.get("failing_ran"),
        Some(&JsonValue::Bool(true))
    );
    assert_eq!(
        harness.dispatched()[0].response,
        text("redacted by the guardrail")
    );
}

#[tokio::test]
async fn deferred_gate_error_stops_the_walk_and_still_logs() {
    let harness = Harness::with_cost(None);
    let mut tag_mode = Hooked::named("tagged", Ok(Some(replaced())));
    tag_mode.guardrail = Some(FakeGuard::new("tagged", Gate::TagMode));
    let tagged = Arc::new(tag_mode);
    let later = Arc::new(Hooked::named("later", Ok(Some(replaced()))));
    let listed = vec![callback(&tagged), callback(&later)];
    harness.arm(
        StreamProducer::ChatWrapper,
        RouteType::Completion,
        harness.source(listed, &[]),
    );
    assert!(harness.park(assembled_response(), None));
    fire(Some(parked(&harness)));
    harness.drain().await;
    assert_eq!(tagged.calls(), 0);
    assert_eq!(later.calls(), 0);
    assert_eq!(harness.dispatched()[0].response, assembled_response());
}

const GUARDRAIL_INFORMATION: &str = "standard_logging_guardrail_information";

fn field<'json>(bucket: Option<&'json Json>, name: &str) -> Option<&'json Json> {
    let Some(Json::Object(fields)) = bucket else {
        return None;
    };
    fields.get(name)
}

// a client id no i64, u64 or f64 holds exactly
fn beyond_u64() -> Json {
    Json::Number(Number::from_str("123456789012345678901234567890").unwrap())
}

fn record_count(records: Option<&Json>) -> usize {
    let Some(Json::List(entries)) = records else {
        return 0;
    };
    entries.len()
}

// A decorated class writes one record when the proxy's hook execution is installed, and none without it
#[rstest]
#[case::recorded(true, 1)]
#[case::without_installed_hooks(false, 0)]
#[tokio::test]
async fn deferred_hook_metadata_and_records_reach_the_logged_state(
    #[case] installed: bool,
    #[case] records: usize,
) {
    let mut harness = Harness::with_cost(None);
    if installed {
        let post_call = Some(LitellmParamsMode::One("post_call".to_owned()));
        let bases = FakeBases(BTreeMap::from([("myCustomGuardrail", post_call)]));
        harness.hooks = Some(hook_execution(bases));
    }
    let alice = BTreeMap::from([("user".to_owned(), GuardrailValue::Text("alice".to_owned()))]);
    lock(&harness.data.0).insert("metadata".to_owned(), GuardrailValue::Object(alice));
    let logged_metadata = object(&[("user", text("alice")), ("account_id", beyond_u64())]);
    lock(&harness.parking.state)
        .litellm_params
        .insert("metadata".to_owned(), logged_metadata);
    let call_params = object(&[("metadata", object(&[("account_id", beyond_u64())]))]);
    lock(&harness.parking.state)
        .model_call_details
        .insert("litellm_params".to_owned(), call_params);
    let hooked = Arc::new(Hooked::named("myCustomGuardrail", Ok(None)));
    harness.arm(
        StreamProducer::ChatWrapper,
        RouteType::Completion,
        harness.source(vec![callback(&hooked)], &[]),
    );
    assert!(harness.park(assembled_response(), None));
    fire(Some(parked(&harness)));
    harness.drain().await;
    assert_eq!(hooked.calls(), 1);
    let dispatched = harness.dispatched();
    assert_eq!(dispatched.len(), 1);
    assert_eq!(dispatched[0].response, assembled_response());
    let logged = dispatched[0].metadata.as_ref();
    assert_eq!(field(logged, "user"), Some(&text("alice")));
    assert_eq!(field(logged, "account_id"), Some(&beyond_u64()));
    assert_eq!(
        field(logged, "myCustomGuardrail_checked"),
        Some(&Json::Bool(true))
    );
    assert_eq!(record_count(field(logged, GUARDRAIL_INFORMATION)), records);
    let call_metadata = field(dispatched[0].call_params.as_ref(), "metadata");
    assert_eq!(field(call_metadata, "account_id"), Some(&beyond_u64()));
    assert_eq!(
        record_count(field(call_metadata, GUARDRAIL_INFORMATION)),
        records
    );
    let request = harness.data.current();
    let Some(GuardrailValue::Object(bucket)) = request.get("metadata") else {
        panic!("the request lost its metadata");
    };
    assert_eq!(
        bucket.get("user"),
        Some(&GuardrailValue::Text("alice".to_owned()))
    );
    assert_eq!(
        bucket.get("myCustomGuardrail_checked"),
        Some(&GuardrailValue::Boolean(true))
    );
    assert!(!request.contains_key("merged"));
}

// request metadata whose record list holds one record named `earlier`
fn earlier_request_metadata() -> GuardrailValue {
    let earlier_record = BTreeMap::from([(
        "guardrail_name".to_owned(),
        GuardrailValue::Text("earlier".to_owned()),
    )]);
    GuardrailValue::Object(BTreeMap::from([(
        GUARDRAIL_INFORMATION.to_owned(),
        GuardrailValue::Array(vec![GuardrailValue::Object(earlier_record)]),
    )]))
}

#[tokio::test]
async fn deferred_records_join_the_logged_records_once() {
    let mut harness = Harness::with_cost(None);
    let post_call = Some(LitellmParamsMode::One("post_call".to_owned()));
    let bases = FakeBases(BTreeMap::from([("myCustomGuardrail", post_call)]));
    harness.hooks = Some(hook_execution(bases));
    lock(&harness.data.0).insert("metadata".to_owned(), earlier_request_metadata());
    let earlier = object(&[("guardrail_name", text("earlier"))]);
    // a record only the logging object holds, as a pre-call guardrail's sync leaves it
    let logged_only = object(&[("guardrail_name", text("logged-only"))]);
    let logged_list = Json::List(vec![logged_only.clone(), earlier.clone()]);
    let logged_records = object(&[(GUARDRAIL_INFORMATION, logged_list)]);
    lock(&harness.parking.state)
        .litellm_params
        .insert("metadata".to_owned(), logged_records);
    let hooked = Arc::new(Hooked::named("myCustomGuardrail", Ok(None)));
    harness.arm(
        StreamProducer::ChatWrapper,
        RouteType::Completion,
        harness.source(vec![callback(&hooked)], &[]),
    );
    assert!(harness.park(assembled_response(), None));
    fire(Some(parked(&harness)));
    harness.drain().await;
    let dispatched = harness.dispatched();
    let Some(Json::List(entries)) = field(dispatched[0].metadata.as_ref(), GUARDRAIL_INFORMATION)
    else {
        panic!("the logged metadata lost its records");
    };
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0], logged_only);
    assert_eq!(entries[1], earlier);
    assert_ne!(entries[2], earlier);
    assert_ne!(entries[2], logged_only);
}

#[tokio::test]
async fn deferred_litellm_metadata_edits_keep_the_logged_bucket() {
    let harness = Harness::with_cost(None);
    let alice = BTreeMap::from([("user".to_owned(), GuardrailValue::Text("alice".to_owned()))]);
    lock(&harness.data.0).insert("litellm_metadata".to_owned(), GuardrailValue::Object(alice));
    lock(&harness.parking.state).litellm_params.insert(
        "litellm_metadata".to_owned(),
        object(&[("account_id", beyond_u64())]),
    );
    let mut marking = Hooked::named("guard", Ok(None));
    marking.bucket = "litellm_metadata";
    let hooked = Arc::new(marking);
    harness.arm(
        StreamProducer::ChatWrapper,
        RouteType::Completion,
        harness.source(vec![callback(&hooked)], &[]),
    );
    assert!(harness.park(assembled_response(), None));
    fire(Some(parked(&harness)));
    harness.drain().await;
    assert_eq!(hooked.calls(), 1);
    let logged = lock(&harness.parking.state)
        .litellm_params
        .get("litellm_metadata")
        .cloned();
    assert_eq!(field(logged.as_ref(), "account_id"), Some(&beyond_u64()));
    assert_eq!(
        field(logged.as_ref(), "guard_checked"),
        Some(&Json::Bool(true))
    );
    assert_eq!(harness.dispatched().len(), 1);
}

fn usage_fields() -> Json {
    object(&[
        ("prompt_tokens", Json::Number(Number::from(2_i64))),
        ("completion_tokens", Json::Number(Number::from(3_i64))),
        ("total_tokens", Json::Number(Number::from(5_i64))),
    ])
}

fn billed_response() -> Json {
    object(&[
        ("object", text("chat.completion")),
        ("usage", usage_fields()),
    ])
}

#[rstest]
#[case::priced(Some(Decimal::from_str("0.25").unwrap()), "0.25")]
#[case::unpriced(None, "0.0")]
fn deferred_discard_for_failure_bills_the_failure_row(
    #[case] cost: Option<Decimal>,
    #[case] billed: &str,
) {
    let harness = Harness::with_cost(cost);
    harness.arm(
        StreamProducer::ChatWrapper,
        RouteType::Completion,
        harness.source(Vec::new(), &[]),
    );
    assert!(harness.park(billed_response(), None));
    let error = StreamWrapError::from(blocked());
    assert!(discard_for_failure(Some(parked(&harness)), &error));
    let Json::Object(fields) = usage_fields() else {
        panic!("the usage fixture is an object");
    };
    let usage = usage_from_mapping(&fields).unwrap();
    assert_eq!(
        harness.call_detail("combined_usage_object"),
        Some(usage_json(&usage))
    );
    assert_eq!(
        harness.call_detail("response_cost"),
        Some(Json::Number(Number::from_str(billed).unwrap()))
    );
    assert!(!harness.armed());
    assert!(harness.parking.parked_assembled().is_none());
}

#[test]
fn deferred_failure_row_without_usage_bills_nothing() {
    let harness = Harness::with_cost(Some(Decimal::ONE));
    harness.arm(
        StreamProducer::ChatWrapper,
        RouteType::Completion,
        harness.source(Vec::new(), &[]),
    );
    assert!(harness.park(assembled_response(), None));
    assert!(discard_for_failure(
        Some(parked(&harness)),
        &StreamWrapError::from(blocked())
    ));
    assert_eq!(harness.call_detail("combined_usage_object"), None);
    assert_eq!(harness.call_detail("response_cost"), None);
}

#[test]
fn deferred_clear_empties_every_parked_value() {
    let harness = Harness::with_cost(None);
    harness.arm(
        StreamProducer::Native(Arc::<RecordedQueue>::clone(&harness.queue)),
        RouteType::Responses,
        harness.source(Vec::new(), &[]),
    );
    assert!(harness.park(assembled_response(), None));
    let ran = Arc::new(Mutex::new(false));
    harness.parking.park(flagged_job(&ran));
    assert_eq!(
        harness.parking.parked_assembled(),
        Some(assembled_response())
    );
    harness.parking.clear_deferred();
    assert!(!harness.armed());
    assert!(harness.parking.parked_assembled().is_none());
    assert!(lock(&harness.parking.parked_job).is_none());
}

#[test]
fn deferred_served_texts_reach_the_logging_state() {
    let harness = Harness::with_cost(None);
    harness
        .parking
        .record_served_texts(Some(vec![Some("hello".to_owned()), None]));
    let state = lock(&harness.parking.state);
    assert_eq!(
        served_texts(&state),
        Some(vec![Some("hello".to_owned()), None])
    );
}

#[test]
fn deferred_dropped_parking_disarms_the_completion() {
    let harness = Harness::with_cost(None);
    harness.arm(
        StreamProducer::ChatWrapper,
        RouteType::Completion,
        harness.source(Vec::new(), &[]),
    );
    let state = Arc::clone(&harness.parking.state);
    // the parking, the armed completion, the recorded success handlers and this test
    assert_eq!(Arc::strong_count(&state), 4);
    drop(harness);
    assert!(lock(&state).parked.on_complete.is_none());
    assert_eq!(Arc::strong_count(&state), 1);
}

#[tokio::test]
async fn deferred_proxy_logging_loads_its_callbacks() {
    let harness = proxy_logging().unwrap();
    let hooked = Arc::new(Hooked::named("listed", Ok(None)));
    add_guardrail_callbacks(&harness.logging, Arc::new(Listed(vec![callback(&hooked)])));
    let loaded = harness.logging.load().await;
    let names: Vec<&str> = loaded
        .callbacks
        .iter()
        .map(|listed| listed.class_name())
        .collect();
    assert_eq!(names, vec!["listed"]);
    assert!(loaded.pipelines.gated_names(&Vec::new()).is_empty());
    assert!(loaded.hooks.is_none());
}

// Startup's installed hook execution is what records a decorated post-call hook in the deferred run
#[tokio::test]
async fn deferred_proxy_logging_loads_the_installed_hooks() {
    let proxy = proxy_logging().unwrap();
    let post_call = Some(LitellmParamsMode::One("post_call".to_owned()));
    let bases = FakeBases(BTreeMap::from([("myCustomGuardrail", post_call)]));
    let execution = hook_execution(bases);
    install_stream_parts(&proxy.logging, installed_parts(&execution)).unwrap();
    let hooked = Arc::new(Hooked::named("myCustomGuardrail", Ok(None)));
    add_guardrail_callbacks(&proxy.logging, Arc::new(Listed(vec![callback(&hooked)])));
    let loaded = proxy.logging.load().await;
    assert!(
        loaded
            .hooks
            .as_ref()
            .is_some_and(|hooks| Arc::ptr_eq(hooks, &execution))
    );
    let harness = Harness::with_cost(None);
    let alice = BTreeMap::from([("user".to_owned(), GuardrailValue::Text("alice".to_owned()))]);
    lock(&harness.data.0).insert("metadata".to_owned(), GuardrailValue::Object(alice));
    harness.arm(
        StreamProducer::ChatWrapper,
        RouteType::Completion,
        Arc::<ProxyLogging>::clone(&proxy.logging),
    );
    assert!(harness.park(assembled_response(), None));
    fire(Some(parked(&harness)));
    harness.drain().await;
    assert_eq!(hooked.calls(), 1);
    let dispatched = harness.dispatched();
    assert_eq!(dispatched.len(), 1);
    let logged = dispatched[0].metadata.as_ref();
    assert_eq!(record_count(field(logged, GUARDRAIL_INFORMATION)), 1);
}
