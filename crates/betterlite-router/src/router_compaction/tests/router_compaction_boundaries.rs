use std::pin::pin;
use std::sync::atomic::Ordering;

use betterlite_models::decisions::Json;
use futures_util::FutureExt as _;
use rstest::rstest;

use betterlite_anthropic::native_compaction::protocol::CompactionProtocol;

use super::support::{
    Reply, chat_payload, chat_reply, compaction_failure, compactor, config, executor, failure,
    fixture, json_map, messages_reply,
};
use crate::compaction_executor::{CompactionExecutor, native_compaction_call};
use crate::compaction_history::contracts::Surface;
use crate::compaction_history::error::ErrorKind;
use crate::router_compaction::arming::reject_recursive_compactor;
use crate::router_compaction::error::{RouterCompactionError, SummaryError};
use crate::router_compaction::summary::identity;

const NO_ROOM: &str =
    "Retained instructions, tools and the latest turn leave no room for a summary";
const STILL_OVER: &str =
    "The summary and retained conversation still exceed the selected deployment's budget";
const NO_WINDOW: &str = "A known input window and a smaller output allowance are required";
const CHAT_TOOL: &str =
    r#"[{"type":"function","function":{"name":"lookup","parameters":{"type":"object"}}}]"#;
const ANTHROPIC_TOOL: &str = r#"[{"name":"lookup","input_schema":{"type":"object"}}]"#;
const CHILD: &str =
    "The selected compactor's effective request is incompatible or exceeds its input budget";

// 3 + older + 100 + latest characters against the fixture's 200-token budget
#[rstest]
#[case::at_the_budget(82, false)]
#[case::one_over(83, true)]
#[tokio::test]
async fn the_budget_decides_compaction(#[case] older: usize, #[case] compacts: bool) {
    let fixture = fixture(config(), Surface::Chat);
    let payload = chat_payload(older, 15);
    let result = fixture.run(payload.clone(), None).await.unwrap();
    assert_eq!(result != payload, compacts);
    assert_eq!(fixture.dispatched().len(), usize::from(compacts));
}

// the retained system turn and latest turn: 3 + latest
#[rstest]
#[case::one_under(196, None)]
#[case::at_the_budget(197, Some(NO_ROOM))]
#[tokio::test]
async fn the_retained_turns_need_room_for_a_summary(
    #[case] latest: usize,
    #[case] reason: Option<&str>,
) {
    let mut fixture = fixture(config(), Surface::Chat);
    fixture.dispatch.reply = Reply::Summary(chat_reply(""));
    // 101 older characters put the whole request one over the 400-token window, so nothing rescues it
    let outcome = fixture.run(chat_payload(101, latest), None).await;
    let error = outcome.unwrap_err();
    match reason {
        Some(text) => {
            assert_eq!(
                compaction_failure(&error),
                Some(failure(ErrorKind::Unavailable, "parent-model", text))
            );
            assert!(fixture.dispatched().is_empty());
        }
        None => assert!(matches!(
            &error,
            RouterCompactionError::Summary(summary) if matches!(**summary, SummaryError::Incomplete(_))
        )),
    }
}

// 3 + 15 retained, 65 prefix characters and the summary; a 217 window keeps the 218 request from the fallback
#[rstest]
#[case::at_the_budget(117, None)]
#[case::one_over(118, Some(STILL_OVER))]
#[tokio::test]
async fn the_compacted_request_is_counted_again(
    #[case] summary: usize,
    #[case] reason: Option<&str>,
) {
    let mut settings = config();
    settings.trigger_ratio = 0.99_f64;
    let mut fixture = fixture(settings, Surface::Chat);
    fixture.target.limits.max_input_tokens = Some(217);
    fixture.target.limits.max_output_tokens = Some(14);
    fixture.dispatch.reply = Reply::Summary(chat_reply(&"s".repeat(summary)));
    let outcome = fixture.run(chat_payload(100, 15), None).await;
    match reason {
        None => assert!(outcome.is_ok_and(|compacted| compacted != chat_payload(100, 15))),
        Some(text) => {
            let error = outcome.unwrap_err();
            assert_eq!(
                compaction_failure(&error),
                Some(failure(ErrorKind::Unavailable, "parent-model", text))
            );
        }
    }
}

// a window too small for the payload makes the wrapper re-raise instead of passing the request on
#[rstest]
#[case::fits_the_window(218, true)]
#[case::over_the_window(217, false)]
#[tokio::test]
async fn an_unavailable_compaction_falls_back_to_the_window(
    #[case] window: i64,
    #[case] passes: bool,
) {
    let mut settings = config();
    settings.model = Some("missing".to_owned());
    settings.trigger_ratio = 0.5_f64;
    let mut fixture = fixture(settings, Surface::Chat);
    fixture.target.limits.max_input_tokens = Some(window);
    fixture.target.limits.max_output_tokens = Some(5);
    let payload = chat_payload(100, 15);
    let outcome = fixture.run(payload.clone(), None).await;
    if passes {
        assert_eq!(outcome.unwrap(), payload);
    } else {
        let error = outcome.unwrap_err();
        assert_eq!(
            compaction_failure(&error).map(|found| found.0),
            Some(ErrorKind::Unavailable)
        );
    }
}

// floor(0.75 * 217) is 162, so an output of 162 leaves no budget and 161 leaves one token
#[rstest]
#[case::no_budget_left(Some(217), Some(162), None, Some(NO_WINDOW))]
#[case::one_token_left(Some(217), Some(161), None, Some(NO_ROOM))]
#[case::capped_without_budget(Some(217), Some(162), Some("compactor"), Some(NO_WINDOW))]
#[case::no_window_without_a_model(None, Some(100), None, None)]
#[case::no_window_with_a_model(None, Some(100), Some("compactor"), Some(NO_WINDOW))]
#[tokio::test]
async fn a_missing_budget_needs_an_uncapped_config(
    #[case] window: Option<i64>,
    #[case] output: Option<i64>,
    #[case] model: Option<&str>,
    #[case] reason: Option<&str>,
) {
    let mut settings = config();
    settings.model = model.map(str::to_owned);
    let mut fixture = fixture(settings, Surface::Chat);
    fixture.target.limits.max_input_tokens = window;
    fixture.target.limits.max_output_tokens = output;
    let payload = chat_payload(100, 15);
    let outcome = fixture.run(payload.clone(), None).await;
    match reason {
        None => assert_eq!(outcome.unwrap(), payload),
        Some(text) => assert_eq!(
            compaction_failure(&outcome.unwrap_err()),
            Some(failure(ErrorKind::Unavailable, "parent-model", text))
        ),
    }
}

// inside a compaction child nothing falls back, so an uncapped config without budget must fit the whole window
#[rstest]
#[case::at_the_window(218, 163, true)]
#[case::one_over_the_window(217, 162, false)]
#[tokio::test]
async fn a_child_without_budget_must_fit_its_window(
    #[case] window: i64,
    #[case] output: i64,
    #[case] passes: bool,
) {
    let mut fixture = fixture(config(), Surface::Chat);
    fixture.target.limits.max_input_tokens = Some(window);
    fixture.target.limits.max_output_tokens = Some(output);
    let payload = chat_payload(100, 15);
    let outcome = native_compaction_call(None, None, fixture.run(payload.clone(), None)).await;
    if passes {
        assert_eq!(outcome.unwrap(), payload);
    } else {
        assert_eq!(
            compaction_failure(&outcome.unwrap_err()),
            Some(failure(ErrorKind::Unavailable, "parent-model", NO_WINDOW))
        );
    }
}

#[rstest]
#[case::zero(Json::Number(serde_json::Number::from(0_u8)))]
#[case::text(Json::Text("five".to_owned()))]
#[case::fraction(Json::Number(serde_json::Number::from_f64(1.5_f64).unwrap()))]
#[case::flag(Json::Bool(true))]
#[tokio::test]
async fn the_output_allowance_must_be_a_positive_integer(#[case] value: Json) {
    let fixture = fixture(config(), Surface::Chat);
    let mut payload = chat_payload(100, 15);
    payload.insert("max_output_tokens".to_owned(), value);
    payload.insert(
        "max_tokens".to_owned(),
        Json::Number(serde_json::Number::from(5_u8)),
    );
    let error = fixture.run(payload, None).await.unwrap_err();
    assert_eq!(
        compaction_failure(&error),
        Some(failure(
            ErrorKind::Rejected,
            "parent-model",
            "The output allowance must be a positive integer"
        ))
    );
}

#[tokio::test]
async fn the_first_set_allowance_wins() {
    let fixture = fixture(config(), Surface::Chat);
    let mut payload = chat_payload(100, 15);
    payload.insert("max_completion_tokens".to_owned(), Json::Null);
    payload.insert(
        "max_output_tokens".to_owned(),
        Json::Number(serde_json::Number::from(5_u8)),
    );
    payload.insert("max_tokens".to_owned(), Json::Text("ignored".to_owned()));
    assert_eq!(fixture.run(payload.clone(), None).await.unwrap(), payload);
}

#[rstest]
#[case::client_managed_over_the_window(217, true)]
#[case::client_managed_at_the_window(218, false)]
#[tokio::test]
async fn client_managed_admission_checks_the_window(#[case] window: i64, #[case] fails: bool) {
    let mut fixture = fixture(config(), Surface::Chat);
    fixture.target.pre_call_checks = true;
    fixture.target.limits.max_input_tokens = Some(window);
    let mut payload = chat_payload(100, 15);
    payload.insert(
        "previous_response_id".to_owned(),
        Json::Text("resp_1".to_owned()),
    );
    let outcome = fixture.run(payload, None).await;
    match outcome {
        Err(RouterCompactionError::Admission(exceeded)) => {
            assert!(fails);
            assert_eq!(
                exceeded.causes,
                "Model=parent-model, Max Input Tokens=217, Got=218"
            );
        }
        Err(other) => panic!("unexpected error {other}"),
        Ok(_) => assert!(!fails),
    }
}

// the child budget: window 400 at ratio 0.9 less 100 output is 260
#[rstest]
#[case::at_the_budget("anthropic/claude-x", 145, None, true)]
#[case::one_over("anthropic/claude-x", 146, None, false)]
#[case::conflicting_default("anthropic/claude-x", 100, Some("tool_choice"), false)]
#[case::not_native("openai/gpt-4o", 100, None, false)]
#[tokio::test]
async fn a_native_child_must_fit_its_compactor(
    #[case] model: &str,
    #[case] older: usize,
    #[case] conflict: Option<&str>,
    #[case] passes: bool,
) {
    let fixture = fixture(config(), Surface::Chat);
    let mut payload = chat_payload(older, 12);
    payload.insert("model".to_owned(), Json::Text(model.to_owned()));
    if let Some(key) = conflict {
        payload.insert(key.to_owned(), Json::Text("auto".to_owned()));
    }
    let outcome = native_compaction_call(None, None, fixture.run_with(payload.clone(), None)).await;
    if passes {
        assert_eq!(outcome.unwrap(), payload);
    } else {
        assert_eq!(
            compaction_failure(&outcome.unwrap_err()),
            Some(failure(ErrorKind::Rejected, model, CHILD))
        );
    }
    assert!(fixture.dispatched().is_empty());
}

#[tokio::test]
async fn a_compactor_inside_a_compaction_is_rejected() {
    reject_recursive_compactor("auto-router").unwrap();
    let error = native_compaction_call(None, None, async {
        reject_recursive_compactor("auto-router")
    })
    .await
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Rejected);
    assert_eq!(error.model, "auto-router");
    assert_eq!(
        error.reason,
        "The compactor must be a regular model group, not an auto-router"
    );
}

#[tokio::test]
async fn a_changed_history_is_rejected_after_the_one_attempt() {
    let fixture = fixture(config(), Surface::Chat);
    fixture.run(chat_payload(100, 15), None).await.unwrap();
    let error = fixture.run(chat_payload(101, 15), None).await.unwrap_err();
    assert_eq!(
        compaction_failure(&error),
        Some(failure(
            ErrorKind::Rejected,
            "parent-model",
            "History changed after this request's single compaction attempt"
        ))
    );
    assert_eq!(fixture.dispatched().len(), 1);
}

// floor(0.9 * window) - 512 must hold the 203 characters of the older history
#[rstest]
#[case::small_fits(795, "small")]
#[case::small_one_short(794, "large")]
#[tokio::test]
async fn the_first_compactor_that_fits_is_selected(#[case] window: i64, #[case] selected: &str) {
    let mut fixture = fixture(config(), Surface::Chat);
    fixture.port.groups = vec![
        ("small".to_owned(), vec![compactor("claude-x", window)]),
        ("large".to_owned(), vec![compactor("claude-x", 100_000)]),
    ];
    fixture.state.lock().unwrap().candidates = vec!["small".to_owned(), "large".to_owned()];
    fixture.run(chat_payload(100, 15), None).await.unwrap();
    let sent = fixture.dispatched();
    assert_eq!(sent[0].get("model"), Some(&Json::Text(selected.to_owned())));
    let received = fixture.port.received.lock().unwrap().clone();
    assert_eq!(received, vec!["parent-model".to_owned(); 2]);
}

#[rstest]
#[case::configured_model_is_the_only_candidate(Some("large"), "large")]
#[case::candidates_in_order(None, "small")]
#[tokio::test]
async fn a_configured_compactor_replaces_the_candidates(
    #[case] model: Option<&str>,
    #[case] selected: &str,
) {
    let mut settings = config();
    settings.model = model.map(str::to_owned);
    let mut fixture = fixture(settings, Surface::Chat);
    fixture.port.groups = vec![
        ("small".to_owned(), vec![compactor("claude-x", 100_000)]),
        ("large".to_owned(), vec![compactor("claude-x", 100_000)]),
    ];
    fixture.state.lock().unwrap().candidates = vec!["small".to_owned()];
    fixture.run(chat_payload(100, 15), None).await.unwrap();
    assert_eq!(
        fixture.dispatched()[0].get("model"),
        Some(&Json::Text(selected.to_owned()))
    );
}

#[tokio::test(start_paused = true)]
async fn a_summary_past_its_timeout_fails() {
    let mut fixture = fixture(config(), Surface::Chat);
    fixture.dispatch.reply = Reply::Pending;
    let error = fixture.run(chat_payload(100, 15), None).await.unwrap_err();
    assert!(matches!(
        &error,
        RouterCompactionError::Summary(summary) if matches!(**summary, SummaryError::Timeout(_))
    ));
}

#[tokio::test]
async fn a_dropped_call_cancels_its_summary_and_the_next_attempt_runs_it_again() {
    let mut fixture = fixture(config(), Surface::Chat);
    fixture.dispatch.reply = Reply::Pending;
    {
        let mut call = pin!(fixture.run(chat_payload(100, 15), None));
        assert!(call.as_mut().now_or_never().is_none());
        assert!(!fixture.dispatch.dropped.load(Ordering::SeqCst))
    };
    assert!(fixture.dispatch.dropped.load(Ordering::SeqCst));
    fixture.dispatch.reply = Reply::Summary(chat_reply("brief"));
    fixture.run(chat_payload(100, 15), None).await.unwrap();
    assert_eq!(fixture.dispatched().len(), 2);
}

// the first attempt decides the summary's privacy, so the run after a dropped call keeps turn_off_message_logging
#[rstest]
#[case::router_dispatch_with_the_setting(false, true)]
#[case::loopback_executor_with_the_setting(true, true)]
#[case::router_dispatch_with_request_metadata(false, false)]
#[case::loopback_executor_with_request_metadata(true, false)]
#[tokio::test]
async fn a_rerun_summary_keeps_the_privacy_of_its_first_attempt(
    #[case] loopback: bool,
    #[case] setting: bool,
) {
    let mut fixture = fixture(config(), Surface::Chat);
    fixture.service.turn_off_message_logging = setting;
    let mut payload = chat_payload(100, 15);
    if !setting {
        payload.insert(
            "metadata".to_owned(),
            Json::Object(json_map(r#"{"turn_off_message_logging":true}"#)),
        );
    }
    fixture.dispatch.reply = Reply::Pending;
    let stalled = executor(Reply::Pending);
    let answering = executor(Reply::Summary(chat_reply("brief")));
    let (first, second): (
        Option<&dyn CompactionExecutor>,
        Option<&dyn CompactionExecutor>,
    ) = if loopback {
        (Some(&stalled), Some(&answering))
    } else {
        (None, None)
    };
    {
        let mut call = pin!(fixture.run(payload.clone(), first));
        assert!(call.as_mut().now_or_never().is_none())
    };
    fixture.dispatch.reply = Reply::Summary(chat_reply("brief"));
    fixture.run(payload, second).await.unwrap();
    let seen = [&fixture.dispatch.seen, &stalled.seen, &answering.seen].map(|log| {
        let entries = log.lock().unwrap();
        entries
            .iter()
            .map(|entry| entry.logging_disabled)
            .collect::<Vec<_>>()
    });
    let expected = if loopback {
        [vec![], vec![true], vec![true]]
    } else {
        [vec![true, true], vec![], vec![]]
    };
    assert_eq!(seen, expected);
}

// a summary call over its own window falls back like _unavailable: 118 + older against the 400-token window
#[rstest]
#[case::exceeded_at_the_window(Reply::Exceeded, 282, true)]
#[case::exceeded_over_the_window(Reply::Exceeded, 283, false)]
#[case::other_failure_at_the_window(Reply::Fail, 282, false)]
#[tokio::test]
async fn a_summary_call_over_its_window_falls_back_to_the_parent_window(
    #[case] reply: Reply,
    #[case] older: usize,
    #[case] passes: bool,
) {
    let mut fixture = fixture(config(), Surface::Chat);
    fixture.dispatch.reply = reply;
    let payload = chat_payload(older, 15);
    let outcome = fixture.run(payload.clone(), None).await;
    if passes {
        assert_eq!(outcome.unwrap(), payload);
    } else {
        assert!(matches!(
            &outcome,
            Err(RouterCompactionError::Summary(summary)) if matches!(**summary, SummaryError::Dispatch(_))
        ));
    }
    assert_eq!(fixture.dispatched().len(), 1);
}

#[rstest]
#[case::executor_failure(Reply::Fail, true)]
#[case::no_compaction_block(Reply::Summary(json_map(r#"{"choices":[]}"#)), false)]
#[tokio::test]
async fn a_failed_summary_is_answered_and_kept(#[case] reply: Reply, #[case] executor_error: bool) {
    let fixture = fixture(config(), Surface::Chat);
    let loopback = executor(reply);
    let error = fixture
        .run(chat_payload(100, 15), Some(&loopback))
        .await
        .unwrap_err();
    let RouterCompactionError::Summary(summary) = error else {
        panic!("not a summary error");
    };
    match &*summary {
        SummaryError::Executor(_) => assert!(executor_error),
        SummaryError::Incomplete(incomplete) => {
            assert!(!executor_error);
            assert_eq!(incomplete.kind, ErrorKind::Rejected);
            assert_eq!(incomplete.model, "compactor");
            assert_eq!(
                incomplete.reason,
                "The provider did not return one complete native compaction block"
            );
        }
        other @ (SummaryError::Dispatch(_)
        | SummaryError::Timeout(_)
        | SummaryError::Response(_)) => panic!("unexpected summary error {other}"),
    }
    let again = fixture.run(chat_payload(100, 15), Some(&loopback)).await;
    again.unwrap_err();
    assert_eq!(loopback.seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_failed_router_dispatch_keeps_its_error() {
    let mut fixture = fixture(config(), Surface::Chat);
    fixture.dispatch.reply = Reply::Fail;
    let error = fixture.run(chat_payload(100, 15), None).await.unwrap_err();
    assert!(matches!(
        &error,
        RouterCompactionError::Summary(summary) if matches!(**summary, SummaryError::Dispatch(_))
    ));
}

#[tokio::test]
async fn a_payload_without_a_model_is_refused() {
    let fixture = fixture(config(), Surface::Chat);
    let mut payload = chat_payload(100, 15);
    payload.shift_remove("model");
    let error = fixture.run(payload, None).await.unwrap_err();
    assert_eq!(
        compaction_failure(&error),
        Some(failure(
            ErrorKind::Conversion,
            "",
            "the compaction payload has no text model"
        ))
    );
}

#[tokio::test]
async fn a_single_text_input_cannot_be_compacted() {
    let mut fixture = fixture(config(), Surface::Responses);
    fixture.target.limits.max_input_tokens = Some(300);
    let payload = json_map(&format!(
        r#"{{"model":"parent-model","input":"{}"}}"#,
        "t".repeat(301)
    ));
    let error = fixture.run(payload, None).await.unwrap_err();
    assert_eq!(
        compaction_failure(&error),
        Some(failure(
            ErrorKind::Unavailable,
            "parent-model",
            "A single user input cannot be compacted without changing the latest request"
        ))
    );
}

#[tokio::test]
async fn a_call_without_a_surface_cannot_be_compacted() {
    let mut fixture = fixture(config(), Surface::Chat);
    fixture.surface = None;
    fixture.target.limits.max_input_tokens = Some(300);
    fixture.target.limits.max_output_tokens = Some(10);
    let error = fixture.run(chat_payload(100, 100), None).await.unwrap_err();
    assert_eq!(
        compaction_failure(&error),
        Some(failure(
            ErrorKind::Unavailable,
            "parent-model",
            "This request surface cannot be compacted"
        ))
    );
}

// the Messages surface carries Anthropic tool params, the chat surface typed chat tools
#[rstest]
#[case::chat_tools_on_chat(Surface::Chat, CHAT_TOOL, true)]
#[case::anthropic_tools_on_messages(Surface::Messages, ANTHROPIC_TOOL, true)]
#[case::anthropic_tools_on_chat(Surface::Chat, ANTHROPIC_TOOL, false)]
#[tokio::test]
async fn the_parent_tools_follow_the_surface(
    #[case] surface: Surface,
    #[case] tools: &str,
    #[case] readable: bool,
) {
    let mut fixture = fixture(config(), surface);
    let reply = if surface == Surface::Messages {
        messages_reply("brief")
    } else {
        chat_reply("brief")
    };
    fixture.dispatch.reply = Reply::Summary(reply);
    let mut payload = chat_payload(100, 15);
    payload.insert("tools".to_owned(), serde_json::from_str(tools).unwrap());
    let outcome = fixture.run(payload, None).await;
    if readable {
        outcome.unwrap();
        assert!(fixture.dispatched()[0].contains_key("tools"));
    } else {
        assert_eq!(
            compaction_failure(&outcome.unwrap_err()).map(|found| found.0),
            Some(ErrorKind::Conversion)
        );
    }
}

#[tokio::test]
async fn responses_tools_must_be_a_list() {
    let fixture = fixture(config(), Surface::Responses);
    let payload = json_map(&format!(
        r#"{{"model":"parent-model","tools":"lookup","input":[{{"type":"message","role":"user","content":"{}"}},{{"type":"message","role":"assistant","content":"{}"}},{{"type":"message","role":"user","content":"latest"}}]}}"#,
        "a".repeat(150),
        "b".repeat(150)
    ));
    let error = fixture.run(payload, None).await.unwrap_err();
    assert_eq!(
        compaction_failure(&error),
        Some(failure(
            ErrorKind::Conversion,
            "parent-model",
            "the compaction payload field tools must be a list"
        ))
    );
}

#[test]
fn the_history_hash_covers_the_protocol() {
    let child = json_map(r#"{"model":"compactor","messages":[{"role":"user","content":"older"}]}"#);
    let chat = identity(CompactionProtocol::Chat, &child).unwrap();
    assert_eq!(identity(CompactionProtocol::Chat, &child).unwrap(), chat);
    assert_ne!(
        identity(CompactionProtocol::Messages, &child).unwrap(),
        chat
    );
}
