#![cfg(test)]

use betterlite_models::decisions::Json;
use betterlite_openai::chat::{FunctionCall, ToolCall};
use indexmap::IndexMap;
use rstest::rstest;
use sha2::{Digest as _, Sha256};

use super::observation::{
    AssistantObservation, CallObservation, ObservedMessage, SUCCESS_STATUS, chosen_model,
    failure_status, last_user_content, recent_tool_results, resolve_session_key, response_headers,
};
use super::record::RecordedCall;
use super::{
    AdaptiveFeedback, FEEDBACK_CONTEXT_MAX_ENTRIES, OWNER_CACHE_TTL_MILLIS,
    SESSION_STATE_MAX_RECORDS, SESSION_STATE_SWEEP_THRESHOLD,
};
use crate::adaptive_classification::constants::{ADAPTIVE_MODEL_HEADER, CHOSEN_MODEL_KEY};
use crate::adaptive_classification::request_type::RequestType;

const T0: u64 = 1_700_000_000_000;
const TTL: u64 = OWNER_CACHE_TTL_MILLIS;

struct CallInput<'input> {
    chosen: &'input str,
    session: &'input str,
    user: &'input str,
    assistant: &'input str,
    now_millis: u64,
}

fn call<'input>(
    chosen: &'input str,
    session: &'input str,
    user: &'input str,
    assistant: &'input str,
    now_millis: u64,
) -> CallInput<'input> {
    CallInput {
        chosen,
        session,
        user,
        assistant,
        now_millis,
    }
}

fn feedback() -> AdaptiveFeedback {
    AdaptiveFeedback::new("probe".to_owned()).unwrap()
}

fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

fn message(role: &str, content: Json) -> ObservedMessage {
    ObservedMessage {
        role: Some(role.to_owned()),
        content: Some(content),
        is_error: false,
    }
}

fn tool_message(content: &str, is_error: bool) -> ObservedMessage {
    ObservedMessage {
        role: Some("tool".to_owned()),
        content: Some(text(content)),
        is_error,
    }
}

fn metadata(chosen: &str, session: Option<&str>, identity: &[(&str, &str)]) -> Json {
    let mut fields = IndexMap::new();
    fields.insert(CHOSEN_MODEL_KEY.to_owned(), text(chosen));
    if let Some(session_id) = session {
        fields.insert("session_id".to_owned(), text(session_id));
    }
    for (name, value) in identity {
        fields.insert((*name).to_owned(), text(value));
    }
    Json::Object(fields)
}

fn params(chosen: &str, session: Option<&str>, identity: &[(&str, &str)]) -> Json {
    let mut fields = IndexMap::new();
    fields.insert("metadata".to_owned(), metadata(chosen, session, identity));
    Json::Object(fields)
}

fn call_observation(
    parameters: Json,
    messages: Vec<ObservedMessage>,
    assistant: Option<&str>,
    tool_calls: Vec<ToolCall>,
) -> CallObservation {
    CallObservation {
        litellm_params: Some(parameters),
        messages,
        response: Some(AssistantObservation {
            content: assistant.map(str::to_owned),
            tool_calls,
        }),
        response_status: None,
        exception_status: None,
    }
}

fn record_success(service: &mut AdaptiveFeedback, input: &CallInput<'_>) -> Option<RecordedCall> {
    let observation = call_observation(
        params(input.chosen, Some(input.session), &[]),
        vec![message("user", text(input.user))],
        Some(input.assistant),
        Vec::new(),
    );
    service.record(&observation, SUCCESS_STATUS, input.now_millis)
}

fn record_turn_with(
    service: &mut AdaptiveFeedback,
    chosen: &str,
    user: &str,
    assistant: &str,
    now_millis: u64,
) -> RecordedCall {
    record_success(service, &call(chosen, "s", user, assistant, now_millis)).unwrap()
}

fn read_file_call() -> ToolCall {
    ToolCall {
        id: "call_1".to_owned(),
        kind: "function".to_owned(),
        function: FunctionCall {
            name: Some("read_file".to_owned()),
            arguments: "path=main.py".to_owned(),
        },
        passthrough: IndexMap::new(),
    }
}

fn transcript_observation() -> CallObservation {
    CallObservation {
        litellm_params: Some(params("fast", Some("s1"), &[])),
        messages: vec![
            message("user", text("please fix the error in my code")),
            tool_message("ok", false),
        ],
        response: Some(AssistantObservation {
            content: Some("the bug is in line 3".to_owned()),
            tool_calls: vec![read_file_call()],
        }),
        response_status: None,
        exception_status: None,
    }
}

#[rstest]
#[case::resolves_the_session_key(derives_the_session_key_from_the_first_four_messages)]
#[case::attributes_feedback(attributes_feedback_to_the_previous_model)]
#[case::keeps_the_original_type(keeps_the_original_type_on_a_general_turn)]
#[case::honors_explicit_ids(honors_explicit_session_ids)]
#[case::isolates_callers(isolates_callers_with_identical_messages)]
#[case::records_failures(records_failures_with_their_status)]
#[case::snapshots_exclude_text(snapshots_leave_transcript_fields_out)]
#[case::counts_a_context_miss(records_without_context_only_counts_the_miss)]
#[case::initial_failure(records_an_initial_failure_from_tool_results)]
#[case::awards_credit_once(awards_clean_credit_once)]
#[case::reads_headers(reads_the_adaptive_model_header)]
#[case::first_text_part(last_user_content_reads_the_first_text_part)]
#[case::skips_without_a_chosen_model(skips_recording_without_a_chosen_model)]
#[case::ignores_stale_tool_results(ignores_tool_messages_before_a_non_tool_message)]
fn adaptive_feedback_behaviors(#[case] scenario: fn()) {
    scenario();
}

#[rstest]
#[case::context_ttl(expires_contexts_at_the_ttl_boundary)]
#[case::state_ttl(expires_session_states_at_the_ttl_boundary)]
#[case::sweep_threshold(sweeps_expired_states_at_the_sweep_threshold)]
#[case::session_cap(caps_session_records_with_lru_eviction)]
#[case::context_cap(caps_feedback_contexts)]
#[case::satisfaction_gate(gates_satisfaction_before_three_turns)]
#[case::satisfaction_awarded(awards_satisfaction_at_three_turns)]
#[case::message_gate(gates_derived_session_keys_on_four_messages)]
#[case::failure_status(maps_failure_statuses)]
fn adaptive_feedback_boundaries(#[case] scenario: fn()) {
    scenario();
}

fn derives_the_session_key_from_the_first_four_messages() {
    let mut parts = IndexMap::new();
    parts.insert("type".to_owned(), text("text"));
    parts.insert("text".to_owned(), text("hello there"));
    let messages = vec![
        message("system", text("policy")),
        message("user", Json::List(vec![Json::Object(parts)])),
        ObservedMessage {
            role: Some("assistant".to_owned()),
            content: None,
            is_error: false,
        },
        message("user", text("write a python function to sort")),
    ];
    let observation = call_observation(
        params("fast", None, &[]),
        messages,
        Some("def sort(): pass"),
        Vec::new(),
    );
    let key = resolve_session_key(&observation).unwrap();
    let anchor = "[{\"content\": \"policy\", \"role\": \"system\"}, \
{\"content\": [{\"text\": \"hello there\", \"type\": \"text\"}], \"role\": \"user\"}, \
{\"content\": null, \"role\": \"assistant\"}, \
{\"content\": \"write a python function to sort\", \"role\": \"user\"}]";
    let expected = hex::encode(Sha256::digest(format!(":::|{anchor}").as_bytes()));
    assert_eq!(key, expected);
    let mut service = feedback();
    let recorded = service.record(&observation, SUCCESS_STATUS, T0).unwrap();
    assert_eq!(recorded.session_key, expected);
    assert_eq!(recorded.request_type, RequestType::CodeGeneration);
    assert!(service.session_state(&expected, "fast").is_some());
}

fn last_user_content_reads_the_first_text_part() {
    let mut image_part = IndexMap::new();
    image_part.insert("type".to_owned(), text("image_url"));
    let mut text_part = IndexMap::new();
    text_part.insert("type".to_owned(), text("text"));
    text_part.insert("text".to_owned(), text("hello there"));
    let messages = vec![message(
        "user",
        Json::List(vec![Json::Object(image_part), Json::Object(text_part)]),
    )];
    assert_eq!(last_user_content(&messages).as_deref(), Some("hello there"));
}

fn skips_recording_without_a_chosen_model() {
    let mut metadata_fields = IndexMap::new();
    metadata_fields.insert("session_id".to_owned(), text("s1"));
    let mut params_fields = IndexMap::new();
    params_fields.insert("metadata".to_owned(), Json::Object(metadata_fields));
    let observation = call_observation(
        Json::Object(params_fields),
        vec![message("user", text("hi"))],
        Some("hello"),
        Vec::new(),
    );
    let mut service = feedback();
    assert!(service.record(&observation, SUCCESS_STATUS, T0).is_none());
    assert!(service.sessions.is_empty());
    assert!(service.feedback_contexts().is_empty());
}

fn attributes_feedback_to_the_previous_model() {
    let mut service = feedback();
    drop(record_turn_with(
        &mut service,
        "fast",
        "write a python function to add",
        "here you go now",
        T0,
    ));
    drop(record_turn_with(
        &mut service,
        "fast",
        "write a rust function to subtract",
        "here you go now",
        T0.saturating_add(1),
    ));
    let third = record_turn_with(
        &mut service,
        "smart",
        "thanks, that worked perfectly",
        "you are welcome",
        T0.saturating_add(2),
    );
    assert_eq!(third.request_type, RequestType::General);
    let fast_delta = third
        .turn
        .bandit_deltas
        .iter()
        .find(|delta| delta.model_name == "fast")
        .unwrap();
    assert_eq!(fast_delta.request_type, RequestType::CodeGeneration);
    assert_eq!(fast_delta.values.alpha.to_bits(), 1.0_f64.to_bits());
    assert_eq!(fast_delta.values.beta.to_bits(), 0.0_f64.to_bits());
    let counters = service.counters();
    assert_eq!(counters.attributed, 1);
    assert_eq!(counters.cross_model, 1);
    assert_eq!(counters.response_updates, 1);
}

fn code_and_general_turns() -> AdaptiveFeedback {
    let mut service = feedback();
    drop(record_success(
        &mut service,
        &call(
            "fast",
            "s1",
            "write a python function to sort",
            "def sort(): pass",
            T0,
        ),
    ));
    drop(record_success(
        &mut service,
        &call(
            "smart",
            "s1",
            "ok do that again",
            "done",
            T0.saturating_add(1),
        ),
    ));
    service
}

fn keeps_the_original_type_on_a_general_turn() {
    let mut service = code_and_general_turns();
    assert_eq!(
        service
            .session_state("s1", "smart")
            .unwrap()
            .classified_type,
        RequestType::CodeGeneration
    );
    drop(record_success(
        &mut service,
        &call(
            "fast",
            "s1",
            "draft an email to my boss",
            "Dear boss",
            T0.saturating_add(2),
        ),
    ));
    let context = service.feedback_contexts.get("s1").unwrap();
    assert_eq!(context.request_type, RequestType::Writing);
    let fast_state = service.session_state("s1", "fast").unwrap();
    assert_eq!(fast_state.classified_type, RequestType::CodeGeneration);
    assert_eq!(fast_state.turn_count, 2);
}

fn honors_explicit_session_ids() {
    let mut service = feedback();
    let mut params_fields = IndexMap::new();
    params_fields.insert("metadata".to_owned(), metadata("fast", Some("nested"), &[]));
    params_fields.insert("litellm_session_id".to_owned(), text("top"));
    let observation = call_observation(
        Json::Object(params_fields),
        vec![message("user", text("hi"))],
        Some("hello"),
        Vec::new(),
    );
    let recorded = service.record(&observation, SUCCESS_STATUS, T0).unwrap();
    assert_eq!(recorded.session_key, "top");
    let mut metadata_fields = IndexMap::new();
    metadata_fields.insert(CHOSEN_MODEL_KEY.to_owned(), text("fast"));
    metadata_fields.insert("litellm_session_id".to_owned(), text("meta"));
    let mut nested_fields = IndexMap::new();
    nested_fields.insert("metadata".to_owned(), Json::Object(metadata_fields));
    let nested_observation = call_observation(
        Json::Object(nested_fields),
        vec![message("user", text("hi"))],
        Some("hello"),
        Vec::new(),
    );
    let nested_recorded = service
        .record(&nested_observation, SUCCESS_STATUS, T0.saturating_add(1))
        .unwrap();
    assert_eq!(nested_recorded.session_key, "meta");
    let explicit_observation = call_observation(
        params("fast", Some("explicit"), &[]),
        vec![message("user", text("hi"))],
        Some("hello"),
        Vec::new(),
    );
    let explicit_recorded = service
        .record(&explicit_observation, SUCCESS_STATUS, T0.saturating_add(2))
        .unwrap();
    assert_eq!(explicit_recorded.session_key, "explicit");
}

fn isolates_callers_with_identical_messages() {
    let first_identity = [
        ("user_api_key_hash", "hash-a"),
        ("user_api_key_user_id", "user-1"),
    ];
    let second_identity = [
        ("user_api_key_hash", "hash-b"),
        ("user_api_key_user_id", "user-1"),
    ];
    let hash_first = derived_key_for(&first_identity);
    let hash_other = derived_key_for(&second_identity);
    let hash_repeated = derived_key_for(&first_identity);
    assert_ne!(hash_first, hash_other);
    assert_eq!(hash_first, hash_repeated);
}

fn derived_key_for(identity: &[(&str, &str)]) -> String {
    let messages = vec![
        message("system", text("policy")),
        message("user", text("hello there")),
        message("assistant", text("hi")),
        message("user", text("write a python function")),
    ];
    let observation = call_observation(
        params("fast", None, identity),
        messages,
        Some("ok"),
        Vec::new(),
    );
    resolve_session_key(&observation).unwrap()
}

fn records_failures_with_their_status() {
    let mut service = feedback();
    let rejected = CallObservation {
        litellm_params: Some(params("fast", Some("s1"), &[])),
        messages: vec![message("user", text("alpha beta"))],
        response: None,
        response_status: Some(429),
        exception_status: Some(429),
    };
    let rejected_status = failure_status(rejected.response_status, rejected.exception_status);
    let recorded = service.record(&rejected, rejected_status, T0).unwrap();
    assert_eq!(recorded.response_status, 429);
    let state = service.session_state("s1", "fast").unwrap();
    assert_eq!(state.terminal_status, Some(429));
    assert_eq!(state.exhaustion_count, 1);
    assert_eq!(state.failure_count, 0);
    let success = record_success(
        &mut service,
        &call("fast", "s2", "gamma delta", "one two", T0.saturating_add(1)),
    )
    .unwrap();
    assert_eq!(success.response_status, 200);
    let mut observation = CallObservation {
        litellm_params: Some(params("fast", Some("s3"), &[])),
        messages: vec![message("user", text("hello"))],
        response: None,
        response_status: Some(502),
        exception_status: Some(429),
    };
    let mapped_status = failure_status(observation.response_status, observation.exception_status);
    let mapped_recorded = service
        .record(&observation, mapped_status, T0.saturating_add(2))
        .unwrap();
    assert_eq!(mapped_recorded.response_status, 502);
    observation.response_status = None;
    let fallback_status = failure_status(observation.response_status, observation.exception_status);
    let fallback_recorded = service
        .record(&observation, fallback_status, T0.saturating_add(3))
        .unwrap();
    assert_eq!(fallback_recorded.response_status, 429);
}

fn snapshots_leave_transcript_fields_out() {
    let mut service = feedback();
    let recorded = service
        .record(&transcript_observation(), SUCCESS_STATUS, T0)
        .unwrap();
    let serialized = serde_json::to_string(&recorded.turn.snapshots[0]).unwrap();
    for sensitive in [
        "last_user_content",
        "last_assistant_content",
        "tool_call_history",
        "pending_tool_calls",
    ] {
        assert!(!serialized.contains(sensitive));
    }
    assert!(serialized.contains("turn_count"));
    let state = service.session_state("s1", "fast").unwrap();
    assert_eq!(
        state.last_user_content.as_deref(),
        Some("please fix the error in my code")
    );
    assert_eq!(
        state.tool_call_history,
        vec!["read_file(path=main.py)".to_owned()]
    );
}

fn records_without_context_only_counts_the_miss() {
    let mut service = feedback();
    let recorded =
        record_success(&mut service, &call("fast", "s1", "forget it", "ok", T0)).unwrap();
    assert_eq!(recorded.turn.combined_delta.disengagement, 0);
    assert_eq!(recorded.turn.combined_delta.failure, 0);
    let state = service.session_state("s1", "fast").unwrap();
    assert_eq!(state.disengagement_count, 0);
    assert_eq!(state.failure_count, 0);
    let counters = service.counters();
    assert_eq!(counters.without_context, 1);
    assert_eq!(counters.attributed, 0);
}

fn records_an_initial_failure_from_tool_results() {
    let mut service = feedback();
    let observation = CallObservation {
        litellm_params: Some(params("fast", Some("s2"), &[])),
        messages: vec![
            message("user", text("alpha beta")),
            tool_message("boom", true),
        ],
        response: None,
        response_status: None,
        exception_status: None,
    };
    let recorded = service.record(&observation, SUCCESS_STATUS, T0).unwrap();
    let failure_delta = recorded
        .turn
        .bandit_deltas
        .iter()
        .find(|delta| delta.model_name == "fast")
        .unwrap();
    assert_eq!(failure_delta.values.alpha.to_bits(), 0.0_f64.to_bits());
    assert_eq!(failure_delta.values.beta.to_bits(), 1.0_f64.to_bits());
    assert_eq!(
        service.session_state("s2", "fast").unwrap().failure_count,
        1
    );
    assert_eq!(
        last_user_content(&observation.messages).as_deref(),
        Some("alpha beta")
    );
    let results = recent_tool_results(&observation.messages);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].content.as_deref(), Some("boom"));
    assert!(results[0].is_error);
}

fn ignores_tool_messages_before_a_non_tool_message() {
    let single_stale = vec![
        tool_message("boom", true),
        message("user", text("please continue")),
    ];
    let double_stale = vec![
        tool_message("one", true),
        tool_message("two", true),
        message("user", text("please continue")),
    ];
    let mut service = feedback();
    for messages in [single_stale, double_stale] {
        assert!(recent_tool_results(&messages).is_empty());
        let session = format!("stale{}", messages.len());
        let observation = CallObservation {
            litellm_params: Some(params("fast", Some(session.as_str()), &[])),
            messages,
            response: None,
            response_status: None,
            exception_status: None,
        };
        let recorded = service.record(&observation, SUCCESS_STATUS, T0).unwrap();
        assert_eq!(recorded.turn.combined_delta.failure, 0);
        let state = service.session_state(&session, "fast").unwrap();
        assert_eq!(state.failure_count, 0);
    }
}

fn awards_clean_credit_once() {
    let mut service = feedback();
    drop(record_turn_with(
        &mut service,
        "fast",
        "write a python function",
        "def f(): pass",
        T0,
    ));
    drop(record_turn_with(
        &mut service,
        "fast",
        "add two numbers to it",
        "def f(): return 1",
        T0.saturating_add(1),
    ));
    let after_two = service.session_state("s", "fast").unwrap();
    assert!(!after_two.clean_credit_awarded);
    drop(record_turn_with(
        &mut service,
        "fast",
        "thanks, that worked",
        "good",
        T0.saturating_add(2),
    ));
    let fourth = record_turn_with(
        &mut service,
        "fast",
        "appreciate it",
        "welcome",
        T0.saturating_add(3),
    );
    assert_eq!(fourth.turn.combined_delta.satisfaction, 0);
    let state = service.session_state("s", "fast").unwrap();
    assert_eq!(state.satisfaction_count, 1);
    assert!(state.clean_credit_awarded);
    assert_eq!(service.counters().attributed, 1);
}

fn reads_the_adaptive_model_header() {
    let mut metadata_fields = IndexMap::new();
    metadata_fields.insert(CHOSEN_MODEL_KEY.to_owned(), text("smart"));
    let headers = response_headers(Some(&Json::Object(metadata_fields))).unwrap();
    assert_eq!(
        headers.get(ADAPTIVE_MODEL_HEADER).map(String::as_str),
        Some("smart")
    );
    assert!(response_headers(Some(&Json::Null)).is_none());
    assert!(response_headers(Some(&text("smart"))).is_none());
    let mut empty = IndexMap::new();
    empty.insert("other".to_owned(), text("value"));
    assert!(response_headers(Some(&Json::Object(empty))).is_none());
    let observation = call_observation(
        params("fast", Some("s"), &[]),
        vec![message("user", text("hi"))],
        Some("hello"),
        Vec::new(),
    );
    assert_eq!(chosen_model(&observation), Some("fast"));
}

fn expires_contexts_at_the_ttl_boundary() {
    let mut service = feedback();
    drop(record_success(
        &mut service,
        &call("fast", "a", "alpha beta", "one two", T0),
    ));
    let boundary = T0.saturating_add(TTL);
    assert_eq!(
        service.live_feedback_context_count(boundary.saturating_sub(1)),
        1
    );
    assert_eq!(service.live_feedback_context_count(boundary), 0);
    assert_eq!(
        service.live_feedback_context_count(boundary.saturating_add(1)),
        0
    );
    assert!(service.feedback_contexts.get("a").is_some());
    drop(record_success(
        &mut service,
        &call("fast", "b", "gamma delta", "three four", boundary),
    ));
    assert_eq!(service.feedback_contexts().len(), 1);
    assert!(service.feedback_contexts.get("a").is_none());
    assert!(service.feedback_contexts.get("b").is_some());
}

fn expires_session_states_at_the_ttl_boundary() {
    let mut service = feedback();
    service.get_or_create_session_state("keep", "fast", RequestType::General, T0);
    service.get_or_create_session_state("drop", "fast", RequestType::General, T0);
    let boundary = T0.saturating_add(TTL);
    service.evict_expired_session_states(boundary.saturating_sub(1));
    assert!(service.session_state("keep", "fast").is_some());
    service.get_or_create_session_state(
        "keep",
        "fast",
        RequestType::General,
        boundary.saturating_sub(1),
    );
    service.evict_expired_session_states(boundary);
    assert!(service.session_state("keep", "fast").is_some());
    assert!(service.session_state("drop", "fast").is_none());
}

fn sweeps_expired_states_at_the_sweep_threshold() {
    let mut service = feedback();
    for index in 0..SESSION_STATE_SWEEP_THRESHOLD {
        service.get_or_create_session_state(&format!("s{index}"), "fast", RequestType::General, T0);
    }
    assert_eq!(service.sessions.len(), SESSION_STATE_SWEEP_THRESHOLD);
    let boundary = T0.saturating_add(TTL);
    service.get_or_create_session_state("fresh", "fast", RequestType::General, boundary);
    assert_eq!(service.sessions.len(), 1);
    assert!(service.session_state("fresh", "fast").is_some());
    assert!(service.session_state("s0", "fast").is_none());
}

fn caps_session_records_with_lru_eviction() {
    let mut service = feedback();
    for index in 0..SESSION_STATE_MAX_RECORDS {
        service.get_or_create_session_state(&format!("s{index}"), "fast", RequestType::General, T0);
    }
    service.get_or_create_session_state("s0", "fast", RequestType::General, T0.saturating_add(1));
    service.get_or_create_session_state(
        "extra",
        "fast",
        RequestType::General,
        T0.saturating_add(2),
    );
    assert_eq!(service.sessions.len(), SESSION_STATE_MAX_RECORDS);
    assert!(service.session_state("s0", "fast").is_some());
    assert!(service.session_state("s1", "fast").is_none());
    assert!(service.session_state("extra", "fast").is_some());
}

fn caps_feedback_contexts() {
    let mut service = feedback();
    for index in 0..FEEDBACK_CONTEXT_MAX_ENTRIES {
        drop(record_success(
            &mut service,
            &call("fast", &format!("c{index}"), "alpha beta", "one two", T0),
        ));
    }
    assert_eq!(
        service.feedback_contexts().len(),
        FEEDBACK_CONTEXT_MAX_ENTRIES
    );
    drop(record_success(
        &mut service,
        &call("fast", "overflow", "alpha beta", "one two", T0),
    ));
    assert_eq!(
        service.feedback_contexts().len(),
        FEEDBACK_CONTEXT_MAX_ENTRIES
    );
    assert!(service.feedback_contexts.get("c0").is_none());
    assert!(service.feedback_contexts.get("overflow").is_some());
}

fn gates_satisfaction_before_three_turns() {
    let mut service = feedback();
    drop(record_turn_with(
        &mut service,
        "fast",
        "alpha beta",
        "one two",
        T0,
    ));
    let second = record_turn_with(
        &mut service,
        "fast",
        "thanks, that worked",
        "three four",
        T0.saturating_add(1),
    );
    assert_eq!(second.turn.combined_delta.satisfaction, 0);
    assert_eq!(
        service
            .session_state("s", "fast")
            .unwrap()
            .satisfaction_count,
        0
    );
}

fn awards_satisfaction_at_three_turns() {
    let mut service = feedback();
    drop(record_turn_with(
        &mut service,
        "fast",
        "alpha beta",
        "one two",
        T0,
    ));
    drop(record_turn_with(
        &mut service,
        "fast",
        "gamma delta",
        "three four",
        T0.saturating_add(1),
    ));
    let third = record_turn_with(
        &mut service,
        "fast",
        "thanks, that worked",
        "five six",
        T0.saturating_add(2),
    );
    assert_eq!(third.turn.combined_delta.satisfaction, 1);
    assert_eq!(
        service
            .session_state("s", "fast")
            .unwrap()
            .satisfaction_count,
        1
    );
}

fn gates_derived_session_keys_on_four_messages() {
    let messages = vec![
        message("system", text("policy")),
        message("user", text("hello")),
        message("assistant", text("hi")),
    ];
    let short = call_observation(
        params("fast", None, &[]),
        messages.clone(),
        Some("hello"),
        Vec::new(),
    );
    assert!(resolve_session_key(&short).is_none());
    let explicit = call_observation(
        params("fast", Some("explicit"), &[]),
        vec![message("user", text("hello"))],
        Some("hi"),
        Vec::new(),
    );
    assert_eq!(resolve_session_key(&explicit).as_deref(), Some("explicit"));
    let mut longer = messages;
    longer.push(message("user", text("write a python function")));
    let derived = call_observation(
        params("fast", None, &[]),
        longer.clone(),
        Some("ok"),
        Vec::new(),
    );
    let four_message_key = resolve_session_key(&derived).unwrap();
    assert_eq!(four_message_key.len(), 64);
    longer.push(message("assistant", text("ok")));
    let extended = call_observation(params("fast", None, &[]), longer, Some("ok"), Vec::new());
    assert_eq!(resolve_session_key(&extended).unwrap(), four_message_key);
}

fn maps_failure_statuses() {
    assert_eq!(failure_status(None, None), 500);
    assert_eq!(failure_status(None, Some(429)), 429);
    assert_eq!(failure_status(Some(502), Some(429)), 502);
    assert_eq!(failure_status(Some(0), None), 0);
}
