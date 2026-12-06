use betterlite_openai::chat::Role;

use crate::classifier_context::images::ClassifierGate;
use crate::classifier_context::payload::{ContextRequest, build_context};
use crate::classifier_context::settings::ContextSettings;
use crate::classifier_context::turn::TurnRole;
use crate::classifier_message_text::markers::DEFAULT_REMINDER_MARKERS;
use crate::classifier_verdict::call::RequestKwargs;

use super::{bounds, context, message, turn};

// every prior ask repeats the current ask, so the depth scan alone reports the conversation
pub(super) fn assert_repeated_asks_keep_the_depth_signal() {
    let messages = [
        message(Role::User, "continue"),
        message(Role::User, "continue"),
    ];
    let repeated = context("continue", None, &messages, &ContextSettings::default()).unwrap();
    assert!(repeated.has_prior_conversation);
    assert!(repeated.prior_turns.is_empty());
    assert_eq!(
        repeated.user_payload,
        "\nConversation so far: ~4 tokens across the request\n\nClassify this message:\ncontinue"
    );
}

// the depth scan reads assistant turns only when the setting includes them
pub(super) fn assert_depth_signal_follows_the_assistant_setting() {
    let messages = [
        message(Role::User, "why is it slow"),
        message(Role::Assistant, "the cache is cold"),
    ];
    let user_only = context(
        "why is it slow",
        None,
        &messages,
        &ContextSettings::default(),
    )
    .unwrap();
    assert!(!user_only.has_prior_conversation);
    assert!(user_only.prior_turns.is_empty());
    assert_eq!(
        user_only.user_payload,
        "\nClassify this message:\nwhy is it slow"
    );
    let with_assistant = context(
        "why is it slow",
        None,
        &messages,
        &bounds(3, 8000, None, true),
    )
    .unwrap();
    assert!(with_assistant.has_prior_conversation);
    assert_eq!(
        with_assistant.prior_turns,
        vec![turn(TurnRole::Assistant, "the cache is cold")]
    );
    assert_eq!(
        with_assistant.user_payload,
        "\nRecent conversation (context only, do not classify these):\n[1] assistant: the cache is cold\n\nConversation so far: ~7 tokens across the request\n\nClassify this message:\nwhy is it slow"
    );
}

// build_context hands the request kwargs to the caller-constraint check; a missing one keeps the prompt
pub(super) fn assert_build_context_forwards_the_request_kwargs() {
    let messages = [message(Role::User, "hello")];
    let kwargs: RequestKwargs =
        serde_json::from_str(r#"{"metadata":{"user_agent":"claude-cli/1"}}"#).unwrap();
    let forwarded = build_context(&ContextRequest {
        prompt: "hello",
        system_prompt: Some("harness rules"),
        request_kwargs: Some(&kwargs),
        messages: &messages,
        markers: DEFAULT_REMINDER_MARKERS,
        encrypted_task: false,
        settings: &ContextSettings::default(),
        gate: ClassifierGate::CallsLlm,
        vision: None,
    })
    .unwrap();
    assert_eq!(forwarded.caller_system_prompt, None);
    assert_eq!(forwarded.user_payload, "\nClassify this message:\nhello");
    let kept = context(
        "hello",
        Some("harness rules"),
        &messages,
        &ContextSettings::default(),
    )
    .unwrap();
    assert_eq!(kept.caller_system_prompt, Some("harness rules".to_owned()));
    assert_eq!(
        kept.user_payload,
        "\nCaller system prompt, quoted as task context:\nharness rules\n\nClassify this message:\nhello"
    );
}
