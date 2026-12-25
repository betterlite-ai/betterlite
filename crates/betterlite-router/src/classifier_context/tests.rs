#![cfg(test)]

use betterlite_config::sections::classifier_context as section;
use betterlite_core::api::response_chat_content::ContentError;
use betterlite_core::api::response_chat_history::error::HistoryError;
use betterlite_core::api::response_chat_request::error::RequestError;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::{ChatMessage, MessageContent, Role};
use indexmap::IndexMap;
use rstest::rstest;

use crate::classifier_message_text::error::ClassifierTextError;
use crate::classifier_message_text::markers::DEFAULT_REMINDER_MARKERS;
use crate::classifier_verdict::call::RequestKwargs;

use super::error::ClassifierContextError;
use super::images::{
    ClassifierGate, ImagePart, ImagePartKind, ImageUrl, VisionSettings, image_parts,
};
use super::native::{NativeRequest, native_payload};
use super::payload::{
    ClassifierContext, ContextRequest, DELEGATED_TASK_TEXT, TaskAsks, UserPayload, build_context,
    caller_constraints, task_asks, user_payload,
};
use super::settings::ContextSettings;
use super::turn::{
    ContextTurn, TRUNCATION_MARKER, TurnRole, context_turns_newest_first, prior_turns, truncate,
    turns_within_budget,
};

mod budget;
mod construction;

const TWO_DATA_IMAGES: &str = r#"[{"type":"text","text":"look"},{"type":"image_url","image_url":{"url":"data:image/png;base64,AAAA"}},{"type":"image_url","image_url":"data:image/png;base64,BBBB"}]"#;
const THREE_DATA_IMAGES: &str = r#"[{"type":"image_url","image_url":{"url":"data:image/png;base64,AAAA"}},{"type":"image_url","image_url":{"url":"data:image/png;base64,BBBB"}},{"type":"image_url","image_url":{"url":"data:image/png;base64,CCCC"}}]"#;

fn message(role: Role, text: &str) -> ChatMessage {
    ChatMessage {
        role,
        content: Some(MessageContent::Text(text.to_owned())),
        name: None,
        tool_calls: None,
        tool_call_id: None,
        passthrough: IndexMap::new(),
    }
}

fn parts_message(role: &str, content: &str) -> ChatMessage {
    let encoded = format!(r#"[{{"role":"{role}","content":{content}}}]"#);
    let mut parsed: Vec<ChatMessage> = serde_json::from_str(&encoded).unwrap();
    parsed.pop().unwrap()
}

fn turn(role: TurnRole, text: &str) -> ContextTurn {
    ContextTurn {
        role,
        text: text.to_owned(),
    }
}

const fn bounds(
    window_size: usize,
    budget_chars: usize,
    per_turn_chars: Option<usize>,
    include_assistant_turns: bool,
) -> ContextSettings {
    ContextSettings {
        window_size,
        budget_chars,
        per_turn_chars,
        include_assistant_turns,
    }
}

const fn vision(max_images: usize, model_declares_vision_support: bool) -> VisionSettings {
    VisionSettings {
        enabled: true,
        max_images,
        model_declares_vision_support,
    }
}

fn image(url: &str) -> ImagePart {
    ImagePart {
        kind: ImagePartKind::ImageUrl,
        image_url: ImageUrl {
            url: url.to_owned(),
        },
    }
}

fn json_input(text: &str) -> Json {
    serde_json::from_str(text).unwrap()
}

fn context(
    prompt: &str,
    system_prompt: Option<&str>,
    messages: &[ChatMessage],
    settings: &ContextSettings,
) -> Result<ClassifierContext, ClassifierContextError> {
    build_context(&ContextRequest {
        prompt,
        system_prompt,
        request_kwargs: None,
        messages,
        markers: DEFAULT_REMINDER_MARKERS,
        encrypted_task: false,
        settings,
        gate: ClassifierGate::CallsLlm,
        vision: None,
    })
}

#[rstest]
#[case::truncate_keeps_head_and_tail(assert_truncate_keeps_head_and_tail)]
#[case::truncate_counts_characters(assert_truncate_counts_characters)]
#[case::context_turns_are_newest_first(assert_context_turns_are_newest_first)]
#[case::context_turns_include_assistant(assert_context_turns_include_assistant_when_asked)]
#[case::reminder_only_turns_are_skipped(assert_reminder_only_turns_are_skipped)]
#[case::depth_signal_counts_turns(assert_depth_signal_counts_eligible_turns)]
#[case::prior_turns_exclude_the_ask(assert_prior_turns_exclude_the_current_ask)]
#[case::prior_turns_are_oldest_first(assert_prior_turns_are_oldest_first)]
#[case::prior_turns_include_assistant(assert_prior_turns_include_assistant_when_asked)]
#[case::prior_turns_clamp_each_turn(assert_prior_turns_apply_the_per_turn_clamp)]
#[case::user_payload_quotes_every_section(assert_user_payload_quotes_every_section)]
#[case::user_payload_labels_roles(assert_user_payload_labels_roles)]
#[case::user_payload_without_context(assert_user_payload_without_context)]
#[case::empty_system_prompt_is_not_quoted(assert_empty_system_prompt_is_not_quoted)]
#[case::caller_constraints_drop_claude_code(assert_caller_constraints_drop_claude_code)]
#[case::caller_constraints_keep_other_agents(assert_caller_constraints_keep_other_agents)]
#[case::task_asks_open_with_the_oldest(assert_task_asks_open_with_the_oldest_ask)]
#[case::task_asks_single_ask(assert_task_asks_use_a_single_ask_as_the_opening)]
#[case::task_asks_fall_back_to_the_prompt(assert_task_asks_fall_back_to_the_prompt)]
#[case::encrypted_tasks_delegate(assert_encrypted_tasks_delegate)]
#[case::context_quotes_prior_turns(assert_context_quotes_prior_turns)]
#[case::encrypted_context_keeps_prior_turns(assert_encrypted_context_keeps_prior_turns)]
#[case::zero_window_disables_context(assert_zero_window_disables_context)]
#[case::images_from_the_newest_user(assert_images_come_from_the_newest_user_turn)]
#[case::images_need_the_llm_gate(assert_images_need_the_llm_gate)]
#[case::images_skip_remote_and_older(assert_images_skip_remote_urls_and_older_turns)]
#[case::native_payload_messages_and_task(assert_native_payload_carries_messages_and_task)]
#[case::native_payload_response_formats(assert_native_payload_transforms_every_response_format)]
#[case::repeated_asks_keep_the_depth_signal(
    construction::assert_repeated_asks_keep_the_depth_signal
)]
#[case::depth_counts_assistant_turns(
    construction::assert_depth_signal_follows_the_assistant_setting
)]
#[case::build_context_forwards_request_kwargs(
    construction::assert_build_context_forwards_the_request_kwargs
)]
fn classifier_context_behaviors(#[case] check: fn()) {
    check();
}

#[rstest]
#[case::truncate_at_the_limit(assert_truncate_keeps_text_at_the_limit)]
#[case::truncate_tiny_limits(assert_truncate_handles_zero_and_tiny_limits)]
#[case::budget_keeps_an_exact_fit(assert_budget_keeps_an_exact_fit)]
#[case::budget_cuts_at_exactly_120(assert_budget_cuts_a_boundary_at_exactly_120)]
#[case::budget_drops_below_120(assert_budget_drops_a_boundary_below_120)]
#[case::budget_with_nothing_fitting(assert_budget_returns_nothing_when_nothing_fits)]
#[case::budget_stops_at_the_first_overflow(assert_budget_stops_at_the_first_overflow)]
#[case::window_bounds_the_prior_turns(assert_window_bounds_the_prior_turns)]
#[case::prior_turns_drop_repeated_asks(assert_prior_turns_drop_repeated_asks)]
#[case::reminder_only_turns_spend_no_slot(assert_reminder_only_turns_spend_no_window_slot)]
#[case::per_turn_clamp_at_the_limit(assert_per_turn_clamp_keeps_text_at_the_limit)]
#[case::images_cap_at_max_images(assert_images_cap_at_max_images)]
#[case::image_url_errors_name_the_field(assert_image_url_errors_name_the_field)]
#[case::text_part_errors_name_the_index(assert_text_part_errors_name_their_index)]
#[case::native_payload_surfaces_history_errors(assert_native_payload_surfaces_history_errors)]
#[case::asks_at_the_second_turn(assert_asks_select_at_the_second_turn)]
#[case::caller_constraints_read_both_metadata(assert_caller_constraints_read_both_metadata_dicts)]
#[case::default_bounds(assert_default_bounds_match_the_declaration)]
#[case::from_config_bounds(assert_from_config_bounds)]
#[case::budget_quotes_a_single_huge_turn(budget::assert_budget_quotes_the_only_turn_truncated)]
#[case::per_turn_clamp_runs_before_the_budget(budget::assert_per_turn_clamp_precedes_the_budget)]
#[case::native_payload_rejects_mistyped_response_formats(
    assert_native_payload_rejects_mistyped_response_formats
)]
fn classifier_context_boundaries(#[case] check: fn()) {
    check();
}

fn assert_truncate_keeps_head_and_tail() {
    let text = "0123456789".repeat(20);
    let expected = format!(
        "{}{TRUNCATION_MARKER}{}",
        "0123456789".repeat(3),
        "0123456789".repeat(7)
    );
    assert_eq!(truncate(&text, 100), expected);
}

fn assert_truncate_counts_characters() {
    let text = "\u{e9}".repeat(10);
    let truncated = truncate(&text, 6);
    assert_eq!(
        truncated,
        format!("\u{e9}{TRUNCATION_MARKER}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}")
    );
    assert_eq!(truncated.chars().count(), 9);
}

fn assert_context_turns_are_newest_first() {
    let messages = [
        message(Role::User, "one"),
        message(Role::Assistant, "two"),
        message(Role::User, "three"),
    ];
    assert_eq!(
        context_turns_newest_first(
            &messages,
            false,
            DEFAULT_REMINDER_MARKERS,
            messages.len(),
            None
        )
        .unwrap(),
        vec![turn(TurnRole::User, "three"), turn(TurnRole::User, "one")]
    );
}

fn assert_context_turns_include_assistant_when_asked() {
    let messages = [
        message(Role::User, "one"),
        message(Role::Assistant, "two"),
        message(Role::User, "three"),
    ];
    assert_eq!(
        context_turns_newest_first(
            &messages,
            true,
            DEFAULT_REMINDER_MARKERS,
            messages.len(),
            None
        )
        .unwrap(),
        vec![
            turn(TurnRole::User, "three"),
            turn(TurnRole::Assistant, "two"),
            turn(TurnRole::User, "one"),
        ]
    );
}

fn assert_reminder_only_turns_are_skipped() {
    let messages = [
        message(Role::User, "explain the cache"),
        message(
            Role::User,
            "<system-reminder>token budget exhausted</system-reminder>",
        ),
    ];
    assert_eq!(
        context_turns_newest_first(
            &messages,
            false,
            DEFAULT_REMINDER_MARKERS,
            messages.len(),
            None
        )
        .unwrap(),
        vec![turn(TurnRole::User, "explain the cache")]
    );
}

fn assert_depth_signal_counts_eligible_turns() {
    let single = [message(Role::User, "only")];
    let alone = context("only", None, &single, &ContextSettings::default()).unwrap();
    assert!(!alone.has_prior_conversation);
    let follow_up = [
        message(Role::User, "first"),
        message(Role::Assistant, "reply"),
        message(Role::User, "second"),
    ];
    let continued = context("second", None, &follow_up, &ContextSettings::default()).unwrap();
    assert!(continued.has_prior_conversation);
    let reminder_only = [
        message(Role::User, "first"),
        message(Role::User, "<system-reminder>still here</system-reminder>"),
    ];
    let reminder = context("current", None, &reminder_only, &ContextSettings::default()).unwrap();
    assert!(!reminder.has_prior_conversation);
    let assistant_only = [message(Role::Assistant, "reply")];
    let answered = context(
        "current",
        None,
        &assistant_only,
        &ContextSettings::default(),
    )
    .unwrap();
    assert!(!answered.has_prior_conversation);
}

fn assert_prior_turns_exclude_the_current_ask() {
    let messages = [
        message(Role::User, "continue"),
        message(Role::User, "fix the retry loop"),
    ];
    let bounded = prior_turns(
        &messages,
        Some("fix the retry loop"),
        &bounds(3, 8000, None, false),
        DEFAULT_REMINDER_MARKERS,
    )
    .unwrap();
    assert_eq!(bounded, vec![turn(TurnRole::User, "continue")]);
}

fn assert_prior_turns_are_oldest_first() {
    let messages = [
        message(Role::User, "a"),
        message(Role::User, "b"),
        message(Role::User, "c"),
        message(Role::User, "ask"),
    ];
    let bounded = prior_turns(
        &messages,
        Some("ask"),
        &bounds(2, 8000, None, false),
        DEFAULT_REMINDER_MARKERS,
    )
    .unwrap();
    assert_eq!(bounded.len(), 2);
    assert_eq!(bounded.first().unwrap().text, "b");
    assert_eq!(bounded.last().unwrap().text, "c");
}

fn assert_prior_turns_include_assistant_when_asked() {
    let messages = [
        message(Role::User, "question"),
        message(Role::Assistant, "answer"),
        message(Role::User, "follow-up"),
    ];
    let bounded = prior_turns(
        &messages,
        Some("follow-up"),
        &bounds(2, 8000, None, true),
        DEFAULT_REMINDER_MARKERS,
    )
    .unwrap();
    assert_eq!(bounded.len(), 2);
    assert_eq!(bounded.first().unwrap().role, TurnRole::User);
    assert_eq!(bounded.last().unwrap().text, "answer");
}

fn assert_prior_turns_apply_the_per_turn_clamp() {
    let long = "x".repeat(200);
    let messages = [message(Role::User, &long)];
    let bounded = prior_turns(
        &messages,
        Some("current"),
        &bounds(3, 8000, Some(100), false),
        DEFAULT_REMINDER_MARKERS,
    )
    .unwrap();
    assert_eq!(bounded.len(), 1);
    assert_eq!(bounded.first().unwrap().text.chars().count(), 103);
}

fn assert_user_payload_quotes_every_section() {
    let messages = [message(Role::User, "12345678")];
    let prior = vec![turn(TurnRole::User, "earlier")];
    let payload = user_payload(&UserPayload {
        prompt: "now",
        system_prompt: Some("be terse"),
        prior_turns: &prior,
        messages: &messages,
        has_prior_conversation: true,
        label_roles: false,
    })
    .unwrap();
    assert_eq!(
        payload,
        "\nCaller system prompt, quoted as task context:\nbe terse\n\nRecent conversation (context only, do not classify these):\n[1] earlier\n\nConversation so far: ~2 tokens across the request\n\nClassify this message:\nnow"
    );
}

fn assert_user_payload_labels_roles() {
    let messages = [message(Role::User, "12345678")];
    let prior = vec![
        turn(TurnRole::User, "earlier"),
        turn(TurnRole::Assistant, "reply"),
    ];
    let payload = user_payload(&UserPayload {
        prompt: "now",
        system_prompt: None,
        prior_turns: &prior,
        messages: &messages,
        has_prior_conversation: false,
        label_roles: true,
    })
    .unwrap();
    assert_eq!(
        payload,
        "\nRecent conversation (context only, do not classify these):\n[1] user: earlier\n[2] assistant: reply\n\nClassify this message:\nnow"
    );
}

fn assert_user_payload_without_context() {
    let payload = user_payload(&UserPayload {
        prompt: "hello",
        system_prompt: None,
        prior_turns: &[],
        messages: &[],
        has_prior_conversation: false,
        label_roles: false,
    })
    .unwrap();
    assert_eq!(payload, "\nClassify this message:\nhello");
}

fn assert_empty_system_prompt_is_not_quoted() {
    let payload = user_payload(&UserPayload {
        prompt: "ask",
        system_prompt: Some(""),
        prior_turns: &[],
        messages: &[],
        has_prior_conversation: false,
        label_roles: false,
    })
    .unwrap();
    assert_eq!(payload, "\nClassify this message:\nask");
}

fn assert_caller_constraints_drop_claude_code() {
    let cli: RequestKwargs =
        serde_json::from_str(r#"{"litellm_metadata":{"user_agent":"claude-cli/2.0"}}"#).unwrap();
    assert_eq!(caller_constraints(Some("rules"), Some(&cli)), None);
    let code: RequestKwargs =
        serde_json::from_str(r#"{"metadata":{"user_agent":"claude-code/1.0"}}"#).unwrap();
    assert_eq!(caller_constraints(Some("rules"), Some(&code)), None);
    assert_eq!(
        caller_constraints(Some("rules"), None),
        Some("rules".to_owned())
    );
    assert_eq!(caller_constraints(None, Some(&cli)), None);
}

fn assert_caller_constraints_keep_other_agents() {
    let other: RequestKwargs =
        serde_json::from_str(r#"{"metadata":{"user_agent":"codex-cli/1.0"}}"#).unwrap();
    assert_eq!(
        caller_constraints(Some("rules"), Some(&other)),
        Some("rules".to_owned())
    );
    let upper: RequestKwargs =
        serde_json::from_str(r#"{"metadata":{"user_agent":"Claude-CLI/1.0"}}"#).unwrap();
    assert_eq!(
        caller_constraints(Some("rules"), Some(&upper)),
        Some("rules".to_owned())
    );
}

fn assert_task_asks_open_with_the_oldest_ask() {
    let messages = [
        message(Role::User, "first"),
        message(Role::Assistant, "reply"),
        message(Role::User, "second"),
    ];
    let asks = task_asks("second", &messages, DEFAULT_REMINDER_MARKERS, false).unwrap();
    assert_eq!(
        asks,
        TaskAsks {
            opening_task: "first".to_owned(),
            latest_follow_up: Some("second".to_owned()),
        }
    );
}

fn assert_task_asks_use_a_single_ask_as_the_opening() {
    let messages = [message(Role::User, "first")];
    let asks = task_asks("first", &messages, DEFAULT_REMINDER_MARKERS, false).unwrap();
    assert_eq!(
        asks,
        TaskAsks {
            opening_task: "first".to_owned(),
            latest_follow_up: None,
        }
    );
}

fn assert_task_asks_fall_back_to_the_prompt() {
    let messages = [message(Role::Assistant, "reply")];
    let asks = task_asks("current", &messages, DEFAULT_REMINDER_MARKERS, false).unwrap();
    assert_eq!(asks.opening_task, "current");
    assert_eq!(asks.latest_follow_up, None);
}

fn assert_encrypted_tasks_delegate() {
    let messages = [message(Role::User, "first"), message(Role::User, "second")];
    let asks = task_asks("second", &messages, DEFAULT_REMINDER_MARKERS, true).unwrap();
    assert_eq!(
        asks,
        TaskAsks {
            opening_task: DELEGATED_TASK_TEXT.to_owned(),
            latest_follow_up: None,
        }
    );
}

fn assert_context_quotes_prior_turns() {
    let messages = [
        message(Role::User, "first"),
        message(Role::Assistant, "reply"),
        message(Role::User, "current"),
    ];
    let context = context("current", None, &messages, &ContextSettings::default()).unwrap();
    assert_eq!(context.prior_turns, vec![turn(TurnRole::User, "first")]);
    assert!(context.has_prior_conversation);
    assert_eq!(context.opening_task, "first");
    assert_eq!(context.latest_follow_up, Some("current".to_owned()));
    assert_eq!(context.caller_system_prompt, None);
    assert!(context.images.is_empty());
    assert_eq!(
        context.user_payload,
        "\nRecent conversation (context only, do not classify these):\n[1] first\n\nConversation so far: ~3 tokens across the request\n\nClassify this message:\ncurrent"
    );
}

fn assert_encrypted_context_keeps_prior_turns() {
    let messages = [message(Role::User, "older")];
    let context = build_context(&ContextRequest {
        prompt: "current",
        system_prompt: None,
        request_kwargs: None,
        messages: &messages,
        markers: DEFAULT_REMINDER_MARKERS,
        encrypted_task: true,
        settings: &ContextSettings::default(),
        gate: ClassifierGate::CallsLlm,
        vision: None,
    })
    .unwrap();
    assert_eq!(context.prior_turns, vec![turn(TurnRole::User, "older")]);
    assert!(!context.has_prior_conversation);
    assert_eq!(context.opening_task, DELEGATED_TASK_TEXT);
    assert_eq!(context.latest_follow_up, None);
    assert_eq!(
        context.user_payload,
        format!(
            "\nRecent conversation (context only, do not classify these):\n[1] older\n\nClassify this message:\n{DELEGATED_TASK_TEXT}"
        )
    );
}

fn assert_zero_window_disables_context() {
    let messages = [message(Role::User, "older"), message(Role::User, "earlier")];
    let context = context("current", None, &messages, &bounds(0, 8000, None, false)).unwrap();
    assert!(context.prior_turns.is_empty());
    assert!(!context.has_prior_conversation);
    assert_eq!(context.user_payload, "\nClassify this message:\ncurrent");
    assert_eq!(context.opening_task, "older");
    assert_eq!(context.latest_follow_up, Some("earlier".to_owned()));
}

fn assert_from_config_bounds() {
    let config = section::Config {
        window_size: 5,
        budget_chars: 1200,
        per_turn_chars: Some(400),
        include_assistant_turns: true,
    };
    assert_eq!(
        ContextSettings::from_config(&config),
        ContextSettings {
            window_size: 5,
            budget_chars: 1200,
            per_turn_chars: Some(400),
            include_assistant_turns: true,
        }
    );
}

fn assert_images_come_from_the_newest_user_turn() {
    let messages = [parts_message("user", TWO_DATA_IMAGES)];
    let found = image_parts(&messages, ClassifierGate::CallsLlm, Some(&vision(3, true))).unwrap();
    assert_eq!(
        found,
        vec![
            image("data:image/png;base64,AAAA"),
            image("data:image/png;base64,BBBB"),
        ]
    );
}

fn assert_images_need_the_llm_gate() {
    let messages = [parts_message("user", TWO_DATA_IMAGES)];
    assert!(
        image_parts(
            &messages,
            ClassifierGate::DoesNotCallLlm,
            Some(&vision(3, true))
        )
        .unwrap()
        .is_empty()
    );
    assert!(
        image_parts(&messages, ClassifierGate::CallsLlm, None)
            .unwrap()
            .is_empty()
    );
    let disabled = VisionSettings {
        enabled: false,
        max_images: 3,
        model_declares_vision_support: true,
    };
    assert!(
        image_parts(&messages, ClassifierGate::CallsLlm, Some(&disabled))
            .unwrap()
            .is_empty()
    );
    let undeclared = VisionSettings {
        enabled: true,
        max_images: 3,
        model_declares_vision_support: false,
    };
    assert!(
        image_parts(&messages, ClassifierGate::CallsLlm, Some(&undeclared))
            .unwrap()
            .is_empty()
    );
}

fn assert_images_skip_remote_urls_and_older_turns() {
    let older = parts_message("user", TWO_DATA_IMAGES);
    let newest = parts_message("user", r#"[{"type":"text","text":"no image here"}]"#);
    assert!(
        image_parts(
            &[older, newest],
            ClassifierGate::CallsLlm,
            Some(&vision(3, true))
        )
        .unwrap()
        .is_empty()
    );
    let remote = r#"[{"type":"image_url","image_url":"https://example.com/a.png"},{"type":"image_url","image_url":"data:image/png;base64,AAAA"}]"#;
    let found = image_parts(
        &[parts_message("user", remote)],
        ClassifierGate::CallsLlm,
        Some(&vision(1, true)),
    )
    .unwrap();
    assert_eq!(found, vec![image("data:image/png;base64,AAAA")]);
}

fn assert_native_payload_carries_messages_and_task() {
    let messages = [
        message(Role::System, "be brief"),
        message(Role::User, "hello"),
    ];
    let format = json_input(r#"{"type":"json_schema"}"#);
    let task = json_input(r#"{"type":"encrypted_task","encrypted_content":"xyz"}"#);
    let payload = native_payload(&NativeRequest {
        messages: &messages,
        response_format: &format,
        encrypted_task: &task,
        reasoning_effort: Some("low"),
    })
    .unwrap();
    let serialized = serde_json::to_string(&payload).unwrap();
    let expected = json_input(
        r#"{
            "input": [
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hello"}]},
                {"type": "encrypted_task", "encrypted_content": "xyz"}
            ],
            "instructions": "be brief",
            "text": {"format": {"type": "json_schema", "name": "response_schema", "schema": {}, "strict": false}},
            "store": false,
            "_require_encrypted_task_support": true,
            "reasoning": {"effort": "low"}
        }"#,
    );
    assert_eq!(json_input(&serialized), expected);
}

fn assert_native_payload_transforms_every_response_format() {
    let messages = [message(Role::User, "hello")];
    let task = json_input(r#"{"type":"encrypted_task","encrypted_content":"xyz"}"#);
    for (format_json, text_json) in [
        (
            r#"{"type":"json_object"}"#,
            r#"{"format":{"type":"json_object"}}"#,
        ),
        (r#"{"type":"text"}"#, r#"{"format":{"type":"text"}}"#),
        (
            r#"{"type":"json_schema","json_schema":{"name":"Decision","schema":{"type":"object"},"strict":true}}"#,
            r#"{"format":{"type":"json_schema","name":"Decision","schema":{"type":"object"},"strict":true}}"#,
        ),
    ] {
        let format = json_input(format_json);
        let payload = native_payload(&NativeRequest {
            messages: &messages,
            response_format: &format,
            encrypted_task: &task,
            reasoning_effort: None,
        })
        .unwrap();
        assert_eq!(payload.text, Some(json_input(text_json)));
        assert_eq!(payload.reasoning, None);
    }
    let unknown = json_input(r#"{"type":"custom"}"#);
    let payload = native_payload(&NativeRequest {
        messages: &messages,
        response_format: &unknown,
        encrypted_task: &task,
        reasoning_effort: None,
    })
    .unwrap();
    assert_eq!(payload.text, None);
}

fn assert_truncate_keeps_text_at_the_limit() {
    assert_eq!(truncate("0123456789", 10), "0123456789");
    assert_eq!(truncate("0123456789a", 10), "012...456789a");
}

fn assert_truncate_handles_zero_and_tiny_limits() {
    assert_eq!(truncate("abcdef", 0), TRUNCATION_MARKER);
    assert_eq!(truncate("abcdef", 3), "...def");
}

fn assert_budget_keeps_an_exact_fit() {
    let turns = vec![turn(TurnRole::User, &"a".repeat(100))];
    assert_eq!(turns_within_budget(&turns, 100), turns);
}

fn assert_budget_cuts_a_boundary_at_exactly_120() {
    let first = "a".repeat(77);
    let second = "0123456789".repeat(20);
    let turns = vec![
        turn(TurnRole::User, &first),
        turn(TurnRole::Assistant, &second),
    ];
    let bounded = turns_within_budget(&turns, 200);
    assert_eq!(bounded.len(), 2);
    let boundary = &bounded[1];
    assert_eq!(boundary.role, TurnRole::Assistant);
    let head: String = second.chars().take(36).collect();
    let tail: String = second.chars().skip(116).collect();
    assert_eq!(boundary.text, format!("{head}{TRUNCATION_MARKER}{tail}"));
    assert_eq!(boundary.text.chars().count(), 123);
}

fn assert_budget_drops_a_boundary_below_120() {
    let first = "a".repeat(78);
    let second = "b".repeat(200);
    let bounded = turns_within_budget(
        &[turn(TurnRole::User, &first), turn(TurnRole::User, &second)],
        200,
    );
    assert_eq!(bounded, vec![turn(TurnRole::User, &first)]);
}

fn assert_budget_returns_nothing_when_nothing_fits() {
    let turns = vec![turn(TurnRole::User, "a")];
    assert!(turns_within_budget(&turns, 0).is_empty());
    let empty: Vec<ContextTurn> = Vec::new();
    assert!(turns_within_budget(&empty, 100).is_empty());
}

fn assert_budget_stops_at_the_first_overflow() {
    let turns = vec![
        turn(TurnRole::User, &"a".repeat(10)),
        turn(TurnRole::User, &"b".repeat(10)),
        turn(TurnRole::User, &"c".repeat(200)),
        turn(TurnRole::User, &"d".repeat(10)),
    ];
    let bounded = turns_within_budget(&turns, 100);
    assert_eq!(
        bounded,
        vec![
            turn(TurnRole::User, &"a".repeat(10)),
            turn(TurnRole::User, &"b".repeat(10)),
        ]
    );
}

fn assert_window_bounds_the_prior_turns() {
    let messages = [
        message(Role::User, "a"),
        message(Role::User, "b"),
        message(Role::User, "c"),
    ];
    assert!(
        prior_turns(
            &messages,
            None,
            &bounds(0, 8000, None, false),
            DEFAULT_REMINDER_MARKERS,
        )
        .unwrap()
        .is_empty()
    );
    let empty: [ChatMessage; 0] = [];
    assert!(
        prior_turns(
            &empty,
            None,
            &bounds(3, 8000, None, false),
            DEFAULT_REMINDER_MARKERS,
        )
        .unwrap()
        .is_empty()
    );
    let one = prior_turns(
        &messages,
        None,
        &bounds(1, 8000, None, false),
        DEFAULT_REMINDER_MARKERS,
    )
    .unwrap();
    assert_eq!(one, vec![turn(TurnRole::User, "c")]);
}

fn assert_prior_turns_drop_repeated_asks() {
    let messages = [
        message(Role::User, "continue"),
        message(Role::User, "continue"),
        message(Role::User, "continue"),
    ];
    let bounded = prior_turns(
        &messages,
        Some("continue"),
        &bounds(3, 8000, None, false),
        DEFAULT_REMINDER_MARKERS,
    )
    .unwrap();
    assert!(bounded.is_empty());
}

fn assert_reminder_only_turns_spend_no_window_slot() {
    let messages = [
        message(Role::User, "a"),
        message(Role::User, "<system-reminder>still here</system-reminder>"),
        message(Role::User, "b"),
    ];
    let bounded = prior_turns(
        &messages,
        Some("current"),
        &bounds(1, 8000, None, false),
        DEFAULT_REMINDER_MARKERS,
    )
    .unwrap();
    assert_eq!(bounded, vec![turn(TurnRole::User, "b")]);
}

fn assert_per_turn_clamp_keeps_text_at_the_limit() {
    let short = "a".repeat(10);
    let messages = [message(Role::User, &short)];
    let bounded = prior_turns(
        &messages,
        None,
        &bounds(3, 8000, Some(10), false),
        DEFAULT_REMINDER_MARKERS,
    )
    .unwrap();
    assert_eq!(bounded, vec![turn(TurnRole::User, &short)]);
}

fn assert_images_cap_at_max_images() {
    let messages = [parts_message("user", THREE_DATA_IMAGES)];
    let found = image_parts(&messages, ClassifierGate::CallsLlm, Some(&vision(2, true))).unwrap();
    assert_eq!(found.len(), 2);
    assert!(
        image_parts(&messages, ClassifierGate::CallsLlm, Some(&vision(0, true)))
            .unwrap()
            .is_empty()
    );
}

fn assert_image_url_errors_name_the_field() {
    let messages = [parts_message(
        "user",
        r#"[{"type":"image_url","image_url":{"url":5}}]"#,
    )];
    let error =
        image_parts(&messages, ClassifierGate::CallsLlm, Some(&vision(1, true))).unwrap_err();
    assert_eq!(error, ClassifierTextError::ImageUrlNotString);
}

fn assert_text_part_errors_name_their_index() {
    let messages = [parts_message(
        "user",
        r#"[{"type":"image_url","image_url":{"url":"data:image/png;base64,AAAA"}},{"type":"text","text":5}]"#,
    )];
    let error = context("current", None, &messages, &ContextSettings::default()).unwrap_err();
    assert!(matches!(
        error,
        ClassifierContextError::Text(ClassifierTextError::PartTextNotString { part: 1 })
    ));
}

fn assert_native_payload_surfaces_history_errors() {
    let messages = [parts_message(
        "user",
        r#"[{"type":"image_url","image_url":{"url":5}}]"#,
    )];
    let format = json_input(r#"{"type":"json_object"}"#);
    let task = json_input("{}");
    let error = native_payload(&NativeRequest {
        messages: &messages,
        response_format: &format,
        encrypted_task: &task,
        reasoning_effort: None,
    })
    .unwrap_err();
    assert!(matches!(
        error,
        ClassifierContextError::History(HistoryError::Content(
            ContentError::InvalidImageUrl { .. }
        ))
    ));
}

fn assert_native_payload_rejects_mistyped_response_formats() {
    let messages = [message(Role::User, "hello")];
    let task = json_input("{}");
    for format_json in [
        r#"{"type":"json_schema","json_schema":5}"#,
        r#"{"type":"json_schema","json_schema":null}"#,
    ] {
        let format = json_input(format_json);
        let error = native_payload(&NativeRequest {
            messages: &messages,
            response_format: &format,
            encrypted_task: &task,
            reasoning_effort: None,
        })
        .unwrap_err();
        assert!(matches!(
            error,
            ClassifierContextError::Request(RequestError::FieldType {
                field: "response_format",
                expected: "a json_schema object"
            })
        ));
    }
}

fn assert_asks_select_at_the_second_turn() {
    let one = [message(Role::User, "only")];
    assert_eq!(
        task_asks("only", &one, DEFAULT_REMINDER_MARKERS, false).unwrap(),
        TaskAsks {
            opening_task: "only".to_owned(),
            latest_follow_up: None,
        }
    );
    let two = [message(Role::User, "first"), message(Role::User, "second")];
    assert_eq!(
        task_asks("second", &two, DEFAULT_REMINDER_MARKERS, false).unwrap(),
        TaskAsks {
            opening_task: "first".to_owned(),
            latest_follow_up: Some("second".to_owned()),
        }
    );
}

fn assert_caller_constraints_read_both_metadata_dicts() {
    let cli_first: RequestKwargs = serde_json::from_str(
        r#"{"litellm_metadata":{"user_agent":"claude-cli/1"},"metadata":{"user_agent":"codex-cli/1"}}"#,
    )
    .unwrap();
    assert_eq!(caller_constraints(Some("rules"), Some(&cli_first)), None);
    let cli_second: RequestKwargs = serde_json::from_str(
        r#"{"litellm_metadata":{"user_agent":"codex-cli/1"},"metadata":{"user_agent":"claude-code/1"}}"#,
    )
    .unwrap();
    assert_eq!(caller_constraints(Some("rules"), Some(&cli_second)), None);
    let numeric: RequestKwargs = serde_json::from_str(r#"{"metadata":{"user_agent":5}}"#).unwrap();
    assert_eq!(
        caller_constraints(Some("rules"), Some(&numeric)),
        Some("rules".to_owned())
    );
    let not_object: RequestKwargs = serde_json::from_str(r#"{"metadata":"claude-cli/1"}"#).unwrap();
    assert_eq!(
        caller_constraints(Some("rules"), Some(&not_object)),
        Some("rules".to_owned())
    );
}

fn assert_default_bounds_match_the_declaration() {
    assert_eq!(
        ContextSettings::default(),
        ContextSettings {
            window_size: 3,
            budget_chars: 8000,
            per_turn_chars: None,
            include_assistant_turns: false,
        }
    );
}
